//! The file-layer rules, stated as tests over synthetic node files.
//!
//! Every test that writes works on a copy of a fixture inside a temp dir; the
//! fixtures under `tests/fixtures/files/` are never modified.

use std::cmp::Ordering;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use lambert_core::clock::{rfc3339_central, today_central, Clock, FixedClock, SystemClock};
use lambert_core::config::{JobPlanSettings, LambertSettings};
use lambert_core::editor::{FrontMatterText, YamlOut};
use lambert_core::history::{HistoryEntry, HistoryLog};
use lambert_core::schema::{
    BlockedReason, ConflictKind, FramerMode, Grain, Lineage, Node, Priority, ResolutionKind, Stamp,
    Status,
};
use lambert_core::validate::{
    is_child_id, is_kebab, is_node_id, is_root_id, parse, split, FieldProblem, ProblemCode, Split,
};
use lambert_core::write::{
    apply_changeset, apply_changeset_failing_rename_at, create_node_file, prepend_front_matter,
    rewrite_front_matter, sha256_hex, Changeset, FileOp, KeyEdit, WriteError, WriteOutcome,
};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/files")
}

fn fixture(name: &str) -> Vec<u8> {
    fs::read(fixtures_dir().join(name)).unwrap_or_else(|e| panic!("fixture {name}: {e}"))
}

fn fixture_names() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(fixtures_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".md"))
        .collect();
    names.sort();
    assert!(names.len() >= 11, "fixtures went missing: {names:?}");
    names
}

fn copy_fixture(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, fixture(name)).unwrap();
    path
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap()
}

fn sha_of(path: &Path) -> String {
    sha256_hex(&read(path))
}

fn block_of(bytes: &[u8]) -> (usize, usize, usize) {
    match split(bytes) {
        Split::Block {
            fm_start,
            fm_end,
            body_start,
        } => (fm_start, fm_end, body_start),
        other => panic!("expected a front-matter block, got {other:?}"),
    }
}

fn front_matter_of(bytes: &[u8]) -> String {
    let (start, end, _) = block_of(bytes);
    String::from_utf8(bytes[start..end].to_vec()).unwrap()
}

fn body_of(bytes: &[u8]) -> &[u8] {
    let (_, _, body_start) = block_of(bytes);
    &bytes[body_start..]
}

fn parse_bytes(bytes: &[u8]) -> Result<Node, Vec<FieldProblem>> {
    parse(&front_matter_of(bytes))
}

fn node_of(name: &str) -> Node {
    parse_bytes(&fixture(name)).unwrap_or_else(|p| panic!("{name} should be valid: {p:?}"))
}

fn problems_in(name: &str) -> Vec<FieldProblem> {
    parse_bytes(&fixture(name)).expect_err("fixture should be invalid")
}

fn problem<'a>(problems: &'a [FieldProblem], field: &str) -> &'a FieldProblem {
    problems
        .iter()
        .find(|p| p.field == field)
        .unwrap_or_else(|| panic!("no problem on {field}: {problems:?}"))
}

fn fields_of(problems: &[FieldProblem]) -> Vec<&str> {
    let mut fields: Vec<&str> = problems.iter().map(|p| p.field.as_str()).collect();
    fields.sort_unstable();
    fields
}

/// `yaml` without top-level `key` (its line and any indented or list lines under it).
fn yaml_without(yaml: &str, key: &str) -> String {
    let prefix = format!("{key}:");
    let mut out = String::new();
    let mut skipping = false;
    for line in yaml.split_inclusive('\n') {
        if line.starts_with(&prefix) {
            skipping = true;
            continue;
        }
        if skipping && (line.starts_with(' ') || line.starts_with('-')) {
            continue;
        }
        skipping = false;
        out.push_str(line);
    }
    out
}

/// `yaml` with extra top-level lines appended.
fn yaml_with(yaml: &str, extra: &str) -> String {
    let mut out = yaml.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(extra);
    out.push('\n');
    out
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
}

fn at(rfc3339: &str) -> Stamp {
    Stamp::At(DateTime::parse_from_rfc3339(rfc3339).unwrap())
}

fn rewrite(path: &Path, edit: impl FnOnce(&mut FrontMatterText)) -> WriteOutcome {
    rewrite_front_matter(path, &sha_of(path), edit).expect("rewrite should succeed")
}

fn assert_no_temp_files(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".lambert-tmp-"),
            "leftover temp file {}",
            entry.path().display()
        );
        if entry.file_type().unwrap().is_dir() {
            assert_no_temp_files(&entry.path());
        }
    }
}

/// Backdate the file's mtime an hour and return what the filesystem reports.
fn backdate(path: &Path) -> SystemTime {
    let old = SystemTime::now() - Duration::from_secs(3600);
    let f = fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(old).unwrap();
    drop(f);
    fs::metadata(path).unwrap().modified().unwrap()
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn set_status_op(path: &Path, read_sha256: &str, status: &str) -> FileOp {
    FileOp::Edit {
        path: path.to_path_buf(),
        read_sha256: read_sha256.to_string(),
        edits: vec![KeyEdit::Set("status".into(), YamlOut::str(status))],
    }
}

/// Three valid node files: a root, a child task, and the commented goal.
fn three_files() -> (TempDir, Vec<PathBuf>) {
    let dir = TempDir::new().unwrap();
    let files = [
        "valid-root.md",
        "valid-child-task.md",
        "comments-unknown-blank.md",
    ]
    .iter()
    .map(|n| copy_fixture(dir.path(), n))
    .collect();
    (dir, files)
}

fn yaml_value(fm: &str) -> serde_yaml::Value {
    serde_yaml::from_str(fm).unwrap_or_else(|e| panic!("front matter is not YAML ({e}):\n{fm}"))
}

// ---------------------------------------------------------------------------
// L1-1  parse reports every fault at once
// ---------------------------------------------------------------------------

#[test]
fn parse_returns_all_four_faults_of_a_four_fault_file_in_one_pass() {
    let problems = problems_in("four-faults.md");
    assert_eq!(
        fields_of(&problems),
        ["done_when", "status", "tags[0]", "title"],
        "{problems:?}"
    );
}

#[test]
fn each_fault_in_the_four_fault_file_carries_the_right_code() {
    let problems = problems_in("four-faults.md");
    assert_eq!(problem(&problems, "title").code, ProblemCode::MissingField);
    assert_eq!(
        problem(&problems, "done_when").code,
        ProblemCode::MissingField
    );
    assert_eq!(problem(&problems, "status").code, ProblemCode::InvalidValue);
    assert_eq!(
        problem(&problems, "tags[0]").code,
        ProblemCode::InvalidValue
    );
}

#[test]
fn status_superseded_is_an_invalid_value_on_status_that_lists_the_allowed_values() {
    let problems = problems_in("four-faults.md");
    let p = problem(&problems, "status");
    assert_eq!(p.code, ProblemCode::InvalidValue);
    for allowed in [
        "framing",
        "ready",
        "blocked",
        "in-progress",
        "done",
        "abandoned",
    ] {
        assert!(
            p.detail.contains(allowed),
            "detail should list {allowed}: {}",
            p.detail
        );
    }
}

#[test]
fn front_matter_that_is_not_yaml_or_not_a_mapping_is_one_unparseable_problem() {
    for yaml in ["node_id: [unclosed\n", "- just\n- a list\n", "plain text\n"] {
        let problems = parse(yaml).unwrap_err();
        assert_eq!(problems.len(), 1, "{yaml:?}: {problems:?}");
        assert_eq!(problems[0].field, "front_matter");
        assert_eq!(problems[0].code, ProblemCode::Unparseable);
    }
}

#[test]
fn nested_faults_name_their_dotted_path() {
    let goal = String::from_utf8(fixture("valid-goal-with-approach.md")).unwrap();
    let yaml = front_matter_of(goal.as_bytes()).replace("kind: merge", "kind: smush");
    let problems = parse(&yaml).unwrap_err();
    let p = problem(&problems, "resolution[1].kind");
    assert_eq!(p.code, ProblemCode::InvalidValue);
    assert!(p.detail.contains("reorder"), "{}", p.detail);

    let yaml = front_matter_of(goal.as_bytes()).replace(
        "  summary: Assemble in three",
        "  xsummary: Assemble in three",
    );
    let problems = parse(&yaml).unwrap_err();
    assert_eq!(
        problem(&problems, "approach.summary").code,
        ProblemCode::MissingField
    );
}

#[test]
fn node_ids_are_kebab_roots_or_dotted_children() {
    for ok in ["demo", "demo-widget", "demo2", "a-1-b"] {
        assert!(is_kebab(ok), "{ok}");
        assert!(is_root_id(ok), "{ok}");
        assert!(is_node_id(ok), "{ok}");
        assert!(!is_child_id(ok), "{ok}");
    }
    for bad in [
        "",
        "Demo",
        "demo--widget",
        "-demo",
        "demo-",
        "demo_widget",
        "de mo",
    ] {
        assert!(!is_kebab(bad), "{bad:?}");
        assert!(!is_root_id(bad), "{bad:?}");
    }
    for ok in ["demo.build", "demo-widget.build-case.step-1"] {
        assert!(is_child_id(ok), "{ok}");
        assert!(is_node_id(ok), "{ok}");
        assert!(!is_root_id(ok), "{ok}");
    }
    for bad in ["demo.", ".demo", "demo..build", "Demo.build", "demo.Build"] {
        assert!(!is_child_id(bad), "{bad:?}");
        assert!(!is_node_id(bad), "{bad:?}");
    }
}

// ---------------------------------------------------------------------------
// L1-2  parse accepts the valid shapes
// ---------------------------------------------------------------------------

#[test]
fn parse_accepts_a_root_node() {
    let n = node_of("valid-root.md");
    assert_eq!(n.node_id, "demo-widget");
    assert_eq!(n.title, "Ship the demo widget");
    assert_eq!(n.grain, Grain::Goal);
    assert_eq!(n.status, Status::Ready);
    assert_eq!(n.parent_id, None);
    assert_eq!(n.priority, Some(Priority::High));
    assert_eq!(n.tags, ["demo", "widget-line"]);
    assert_eq!(n.created, date(2026, 12, 1));
    assert_eq!(n.updated, date(2026, 12, 10));
    assert!(n.approach.is_none() && n.blocked_reason.is_none());
}

#[test]
fn parse_accepts_a_child_task_with_an_approach_and_done_when() {
    let n = node_of("valid-child-task.md");
    assert_eq!(n.node_id, "demo-widget.build-case");
    assert_eq!(n.grain, Grain::Task);
    assert_eq!(n.parent_id.as_deref(), Some("demo-widget"));
    assert_eq!(n.after, ["demo-widget.order-parts"]);
    assert_eq!(
        n.done_when.as_deref(),
        Some("The case closes with a click and survives the drop test.")
    );
    let a = n.approach.expect("approach");
    assert_eq!(
        a.summary,
        "Mould the case in two halves and join them with clips."
    );
    assert_eq!(a.commits_to, ["two-piece case", "snap-fit clips"]);
    assert_eq!(a.touches, ["src/case/mod.rs", "src/case/clips.rs"]);
    assert_eq!(a.interfaces.changes, ["CaseBuilder::build"]);
    assert_eq!(a.interfaces.uses, ["Material::pick"]);
    assert_eq!(a.constraints_read, ["demo-widget"]);
    assert!(n.priority.is_none() && n.tags.is_empty());
}

#[test]
fn parse_accepts_a_goal_with_a_nested_approach_and_a_block_style_resolution_list() {
    let n = node_of("valid-goal-with-approach.md");
    assert_eq!(n.grain, Grain::Goal);
    assert_eq!(n.status, Status::InProgress);
    assert_eq!(n.framer_mode, Some(FramerMode::PickAndRecord));
    assert_eq!(n.mother_jobs, ["job-demo-1"]);
    assert_eq!(n.prs, ["demo-org/demo-repo#12"]);
    assert_eq!(n.plan_docs, ["plans/assembly.md"]);

    let a = n.approach.expect("approach");
    assert_eq!(a.interfaces.changes, ["Assembler::run"]);
    assert_eq!(a.interfaces.uses, ["CaseBuilder::build", "Board::seat"]);
    assert_eq!(
        a.constraints_read,
        ["demo-widget", "demo-widget.build-case"]
    );
    assert_eq!(a.pick_reason.len(), 2);
    assert_eq!(a.pick_reason[0].chose, "Case first");
    assert_eq!(a.pick_reason[0].rejected, ["Board first"]);
    assert_eq!(a.pick_reason[1].rejected, ["First", "Middle"]);

    assert_eq!(n.resolution.len(), 2);
    let (r0, r1) = (&n.resolution[0], &n.resolution[1]);
    assert_eq!(r0.with, "demo-widget.paint");
    assert_eq!(r0.kind, ResolutionKind::Reorder);
    assert_eq!(r0.conflict, ConflictKind::File);
    assert_eq!(r0.first.as_deref(), Some("demo-widget.assembly"));
    assert_eq!(r1.kind, ResolutionKind::Merge);
    assert_eq!(r1.conflict, ConflictKind::Interface);
    assert_eq!(r1.node.as_deref(), Some("demo-widget.assembly-label"));
    assert_eq!(
        r1.reason.as_deref(),
        Some("One station handles both steps.")
    );
}

#[test]
fn committed_at_may_be_a_date() {
    let a = node_of("valid-child-task.md").approach.unwrap();
    assert_eq!(a.committed_at, Stamp::Date(date(2026, 12, 5)));
}

#[test]
fn committed_at_may_be_an_rfc_3339_timestamp() {
    let n = node_of("valid-goal-with-approach.md");
    let a = n.approach.unwrap();
    assert_eq!(a.committed_at, at("2026-12-06T09:15:30-06:00"));
    // The same field kinds are accepted on picks and resolutions.
    assert_eq!(a.pick_reason[0].at, Stamp::Date(date(2026, 12, 6)));
    assert_eq!(a.pick_reason[1].at, at("2026-12-06T09:10:00-06:00"));
    assert_eq!(n.resolution[0].at, at("2026-12-07T14:00:00-06:00"));
    assert_eq!(n.resolution[1].at, Stamp::Date(date(2026, 12, 8)));
}

#[test]
fn committed_at_that_is_neither_date_nor_timestamp_is_invalid() {
    let yaml = front_matter_of(&fixture("valid-child-task.md"))
        .replace("committed_at: 2026-12-05", "committed_at: last tuesday");
    let problems = parse(&yaml).unwrap_err();
    assert_eq!(
        problem(&problems, "approach.committed_at").code,
        ProblemCode::InvalidValue
    );
}

#[test]
fn blocked_reason_may_be_a_single_line_string() {
    let n = node_of("blocked-reason-string.md");
    assert_eq!(
        n.blocked_reason,
        Some(BlockedReason::Line(
            "Waiting for the supplier to confirm the part number".into()
        ))
    );
}

#[test]
fn blocked_reason_may_be_a_question_mapping() {
    let n = node_of("blocked-reason-question.md");
    let Some(BlockedReason::Question(q)) = n.blocked_reason else {
        panic!("expected a question, got {:?}", n.blocked_reason);
    };
    assert_eq!(q.question_id, "q-case-colour");
    assert_eq!(q.what, "Which colour should the demo widget case be?");
    assert_eq!(q.options.len(), 2);
    assert_eq!(q.options[0].label, "Teal");
    assert_eq!(q.options[1].summary, "Cheapest resin, no dye needed.");
    assert_eq!(n.blocked_on, ["question:q-case-colour"]);
}

#[test]
fn a_question_with_fewer_than_two_options_is_invalid() {
    let yaml = front_matter_of(&fixture("blocked-reason-question.md")).replace(
        "    - label: Grey\n      summary: Cheapest resin, no dye needed.\n",
        "",
    );
    let problems = parse(&yaml).unwrap_err();
    assert_eq!(
        problem(&problems, "blocked_reason.options").code,
        ProblemCode::InvalidValue
    );
}

#[test]
fn parse_accepts_a_file_with_comments_unknown_keys_and_blank_lines() {
    let n = node_of("comments-unknown-blank.md");
    assert_eq!(n.node_id, "demo-widget.packaging");
    assert_eq!(n.status, Status::Framing);
    assert_eq!(n.after, ["demo-widget.assembly"]);
    assert_eq!(n.updated, date(2026, 12, 2));
}

#[test]
fn parse_accepts_a_crlf_file() {
    let n = node_of("crlf.md");
    assert_eq!(n.node_id, "demo-widget-crlf");
    assert_eq!(n.priority, Some(Priority::Low));
}

// ---------------------------------------------------------------------------
// L1-3  conditional requirements
// ---------------------------------------------------------------------------

#[test]
fn blocked_on_operator_without_a_blocked_reason_is_a_missing_field_on_blocked_reason() {
    let problems = problems_in("blocked-operator-no-reason.md");
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].field, "blocked_reason");
    assert_eq!(problems[0].code, ProblemCode::MissingField);
}

#[test]
fn priority_and_tags_on_a_child_are_invalid_values() {
    let yaml = yaml_with(
        &front_matter_of(&fixture("valid-child-task.md")),
        "priority: high\ntags: [demo]",
    );
    let problems = parse(&yaml).unwrap_err();
    assert_eq!(fields_of(&problems), ["priority", "tags"], "{problems:?}");
    assert_eq!(
        problem(&problems, "priority").code,
        ProblemCode::InvalidValue
    );
    assert_eq!(problem(&problems, "tags").code, ProblemCode::InvalidValue);
}

#[test]
fn a_task_without_approach_and_done_when_is_missing_each() {
    let yaml = front_matter_of(&fixture("valid-child-task.md"));
    let yaml = yaml_without(&yaml_without(&yaml, "approach"), "done_when");
    let problems = parse(&yaml).unwrap_err();
    assert_eq!(
        fields_of(&problems),
        ["approach", "done_when"],
        "{problems:?}"
    );
    assert!(problems.iter().all(|p| p.code == ProblemCode::MissingField));
}

#[test]
fn a_goal_needs_neither_an_approach_nor_done_when() {
    let yaml = front_matter_of(&fixture("valid-goal-with-approach.md"));
    let node = parse(&yaml_without(&yaml, "approach")).expect("a goal may lack an approach");
    assert!(node.approach.is_none() && node.done_when.is_none());
}

// ---------------------------------------------------------------------------
// L1-4  split
// ---------------------------------------------------------------------------

#[test]
fn split_says_there_is_no_front_matter_when_the_first_line_is_not_a_fence() {
    for bytes in [
        &b""[..],
        b"# Title\n",
        b"\n---\na: 1\n---\n",
        b" ---\na: 1\n---\n",
        b"--- \na: 1\n---\n",
        b"----\na: 1\n---\n",
    ] {
        assert_eq!(split(bytes), Split::NoFrontMatter, "{bytes:?}");
    }
    assert_eq!(split(&fixture("no-front-matter.md")), Split::NoFrontMatter);
}

#[test]
fn split_says_unclosed_when_the_opening_fence_has_no_closing_line() {
    for bytes in [
        &b"---"[..],
        b"---\n",
        b"---\na: 1\n",
        b"---\r\na: 1\r\n",
        b"---\na: 1\n--- trailing\n",
        b"---\na: 1\n----\n",
    ] {
        assert_eq!(split(bytes), Split::Unclosed, "{bytes:?}");
    }
    assert_eq!(split(&fixture("unclosed-front-matter.md")), Split::Unclosed);
}

#[test]
fn split_gives_byte_offsets_of_the_front_matter_and_the_body_for_lf() {
    let bytes = b"---\na: 1\n---\nbody\n";
    assert_eq!(
        split(bytes),
        Split::Block {
            fm_start: 4,
            fm_end: 9,
            body_start: 13
        }
    );
}

#[test]
fn split_gives_byte_offsets_of_the_front_matter_and_the_body_for_crlf() {
    let bytes = b"---\r\na: 1\r\n---\r\nbody\r\n";
    assert_eq!(
        split(bytes),
        Split::Block {
            fm_start: 5,
            fm_end: 11,
            body_start: 16
        }
    );
}

#[test]
fn split_handles_an_empty_block_and_a_closing_fence_at_the_end_of_the_file() {
    assert_eq!(
        split(b"---\n---\nbody"),
        Split::Block {
            fm_start: 4,
            fm_end: 4,
            body_start: 8
        }
    );
    assert_eq!(
        split(b"---\na: 1\n---"),
        Split::Block {
            fm_start: 4,
            fm_end: 9,
            body_start: 12
        }
    );
}

#[test]
fn split_ends_the_front_matter_at_the_first_closing_fence_even_when_the_body_has_more() {
    let bytes = fixture("valid-root.md");
    let (fm_start, fm_end, body_start) = block_of(&bytes);
    assert_eq!(&bytes[..fm_start], b"---\n");
    assert_eq!(&bytes[fm_end..body_start], b"---\n");
    assert!(bytes[body_start..].starts_with(b"# Ship the demo widget"));
    assert!(
        String::from_utf8_lossy(&bytes[body_start..]).contains("\n---\n"),
        "fixture body should carry its own rule lines"
    );
    // A body that opens with a fence of its own is still body.
    let tricky = b"---\na: 1\n---\n---\nnot front matter\n---\n";
    assert_eq!(
        split(tricky),
        Split::Block {
            fm_start: 4,
            fm_end: 9,
            body_start: 13
        }
    );
}

#[test]
fn split_finds_the_block_in_a_crlf_fixture() {
    let bytes = fixture("crlf.md");
    assert!(
        bytes.windows(2).filter(|w| w == b"\r\n").count()
            == bytes.iter().filter(|b| **b == b'\n').count(),
        "crlf fixture must use CRLF on every line; did git rewrite it?"
    );
    let (fm_start, fm_end, body_start) = block_of(&bytes);
    assert_eq!(fm_start, 5);
    assert_eq!(&bytes[fm_end..body_start], b"---\r\n");
    assert!(bytes[body_start..].starts_with(b"# Demo widget saved by a CRLF editor"));
}

#[test]
fn every_fixture_with_front_matter_splits_into_two_fences_around_the_yaml() {
    for name in fixture_names() {
        let bytes = fixture(&name);
        match name.as_str() {
            "no-front-matter.md" => assert_eq!(split(&bytes), Split::NoFrontMatter),
            "unclosed-front-matter.md" => assert_eq!(split(&bytes), Split::Unclosed),
            _ => {
                let (fm_start, fm_end, body_start) = block_of(&bytes);
                assert!(fm_start <= fm_end && fm_end <= body_start, "{name}");
                assert!(bytes[..fm_start].starts_with(b"---"), "{name}");
                assert!(bytes[fm_end..body_start].starts_with(b"---"), "{name}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// L1-5  an unedited editor is lossless
// ---------------------------------------------------------------------------

#[test]
fn an_unedited_front_matter_text_renders_byte_identical_for_every_fixture() {
    for name in fixture_names() {
        let text = String::from_utf8(fixture(&name)).unwrap();
        assert_eq!(
            FrontMatterText::new(&text).render(),
            text,
            "{name} (whole file)"
        );
        if let Split::Block {
            fm_start, fm_end, ..
        } = split(text.as_bytes())
        {
            let fm = &text[fm_start..fm_end];
            assert_eq!(
                FrontMatterText::new(fm).render(),
                fm,
                "{name} (front matter)"
            );
        }
    }
}

#[test]
fn an_unedited_front_matter_text_is_lossless_for_odd_input() {
    for text in [
        "",
        "a: 1",
        "\n\n",
        "# only a comment\n",
        "  indented first\nkey: v\n",
        "stray line\nkey: v\n\n\n",
        "a: 1\r\nb: 2\n",
        "list:\n- x\n- y\nnext: z\n",
        "text: |\n  block\n\n  scalar\nnext: z",
    ] {
        assert_eq!(FrontMatterText::new(text).render(), text, "{text:?}");
    }
}

// ---------------------------------------------------------------------------
// L1-6  rewrite_front_matter edits a key and nothing else
// ---------------------------------------------------------------------------

#[test]
fn setting_status_changes_that_line_only_and_leaves_the_body_bytes_alone() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "comments-unknown-blank.md");
    let before = read(&path);

    let outcome = rewrite(&path, |fm| fm.set("status", &YamlOut::str("ready")));

    let after = read(&path);
    assert_eq!(
        outcome,
        WriteOutcome::Written {
            after_sha256: sha256_hex(&after)
        }
    );
    assert_eq!(body_of(&after), body_of(&before));
    assert_eq!(
        front_matter_of(&after),
        front_matter_of(&before).replace("status: framing", "status: ready")
    );
    assert_eq!(parse_bytes(&after).unwrap().status, Status::Ready);
    assert_no_temp_files(dir.path());
}

fn approach_value() -> YamlOut {
    YamlOut::Map(vec![
        (
            "summary".into(),
            YamlOut::str("Pour the resin, then trim the flash."),
        ),
        (
            "commits_to".into(),
            YamlOut::strs(["resin pour", "flash trim"]),
        ),
        ("touches".into(), YamlOut::strs(["src/pack/mod.rs"])),
        (
            "interfaces".into(),
            YamlOut::Map(vec![
                ("changes".into(), YamlOut::strs(["Packer::run"])),
                ("uses".into(), YamlOut::strs(["Box::seal", "Label::print"])),
            ]),
        ),
        ("committed_at".into(), YamlOut::Date(date(2026, 12, 22))),
    ])
}

fn resolution_value() -> YamlOut {
    YamlOut::List(vec![
        YamlOut::Map(vec![
            ("with".into(), YamlOut::str("demo-widget.assembly")),
            ("kind".into(), YamlOut::str("reorder")),
            ("conflict".into(), YamlOut::str("file")),
            (
                "detail".into(),
                YamlOut::str("Both edit jig.rs: order matters"),
            ),
            ("at".into(), YamlOut::str("2026-12-22T09:30:00-06:00")),
            ("first".into(), YamlOut::str("demo-widget.assembly")),
        ]),
        YamlOut::Map(vec![
            ("with".into(), YamlOut::str("demo-widget.label")),
            ("kind".into(), YamlOut::str("accept")),
            ("conflict".into(), YamlOut::str("semantic")),
            ("detail".into(), YamlOut::str("Reviewed, no action needed")),
            ("at".into(), YamlOut::Date(date(2026, 12, 22))),
        ]),
    ])
}

#[test]
fn setting_status_then_an_approach_map_then_a_resolution_list_disturbs_nothing_else() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "comments-unknown-blank.md");
    let original = read(&path);
    let original_fm = front_matter_of(&original);
    let original_body = body_of(&original).to_vec();

    rewrite(&path, |fm| fm.set("status", &YamlOut::str("ready")));
    let step1 = read(&path);
    let step1_fm = front_matter_of(&step1);
    assert_eq!(
        step1_fm,
        original_fm.replace("status: framing", "status: ready")
    );

    rewrite(&path, |fm| fm.set("approach", &approach_value()));
    let step2 = read(&path);
    let step2_fm = front_matter_of(&step2);
    assert!(
        step2_fm.starts_with(&step1_fm),
        "existing lines must stay put"
    );
    assert!(step2_fm.len() > step1_fm.len());
    assert!(
        step2_fm
            .lines()
            .last()
            .unwrap()
            .starts_with("  committed_at:"),
        "the approach entry is the new last entry"
    );

    rewrite(&path, |fm| fm.set("resolution", &resolution_value()));
    let step3 = read(&path);
    let step3_fm = front_matter_of(&step3);
    assert!(
        step3_fm.starts_with(&step2_fm),
        "existing lines must stay put"
    );
    assert!(step3_fm.len() > step2_fm.len());

    // The bytes after the closing fence never move.
    for bytes in [&step1, &step2, &step3] {
        assert_eq!(body_of(bytes), original_body.as_slice());
    }
    // Every original line other than the status line is still there, in order,
    // with its comment, unknown key and blank line.
    let kept: Vec<&str> = step3_fm.lines().collect();
    for (i, line) in original_fm.lines().enumerate() {
        let expected = if line.starts_with("status:") {
            "status: ready # the operator flips this by hand"
        } else {
            line
        };
        assert_eq!(kept[i], expected, "line {i}");
    }
    assert!(!step3.contains(&b'\r'), "an LF file stays LF");

    // And the values written read back through parse.
    let node = parse_bytes(&step3).expect("edited file is still a valid node");
    assert_eq!(node.status, Status::Ready);
    let a = node.approach.expect("approach");
    assert_eq!(a.summary, "Pour the resin, then trim the flash.");
    assert_eq!(a.commits_to, ["resin pour", "flash trim"]);
    assert_eq!(a.touches, ["src/pack/mod.rs"]);
    assert_eq!(a.interfaces.changes, ["Packer::run"]);
    assert_eq!(a.interfaces.uses, ["Box::seal", "Label::print"]);
    assert_eq!(a.committed_at, Stamp::Date(date(2026, 12, 22)));
    assert_eq!(node.resolution.len(), 2);
    assert_eq!(node.resolution[0].kind, ResolutionKind::Reorder);
    assert_eq!(node.resolution[0].detail, "Both edit jig.rs: order matters");
    assert_eq!(node.resolution[0].at, at("2026-12-22T09:30:00-06:00"));
    assert_eq!(
        node.resolution[0].first.as_deref(),
        Some("demo-widget.assembly")
    );
    assert_eq!(node.resolution[1].kind, ResolutionKind::Accept);
    assert_eq!(node.resolution[1].conflict, ConflictKind::Semantic);
    assert_eq!(node.resolution[1].at, Stamp::Date(date(2026, 12, 22)));
    assert_no_temp_files(dir.path());
}

#[test]
fn replacing_a_multi_line_key_replaces_all_its_lines_and_keeps_the_blank_line_after_it() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "comments-unknown-blank.md");
    let before = front_matter_of(&read(&path));

    rewrite(&path, |fm| {
        fm.set(
            "after",
            &YamlOut::strs(["demo-widget.paint", "demo-widget.label"]),
        )
    });

    let after = front_matter_of(&read(&path));
    assert_eq!(
        after,
        before.replace(
            "after:\n  - demo-widget.assembly\n",
            "after: [demo-widget.paint, demo-widget.label]\n"
        )
    );
    assert!(after.contains("]\n\nblocked_on: []"), "blank line survives");
}

#[test]
fn a_crlf_file_stays_crlf_on_every_line_the_edit_writes() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "crlf.md");
    let before = read(&path);

    rewrite(&path, |fm| {
        fm.set("status", &YamlOut::str("in-progress"));
        fm.set("approach", &approach_value());
        fm.set("resolution", &resolution_value());
    });

    let after = read(&path);
    let bare_lf = after
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'\n')
        .filter(|(i, _)| *i == 0 || after[i - 1] != b'\r')
        .count();
    assert_eq!(
        bare_lf,
        0,
        "every newline must be CRLF:\n{}",
        String::from_utf8_lossy(&after)
    );
    assert_eq!(body_of(&after), body_of(&before));
    let node = parse_bytes(&after).unwrap();
    assert_eq!(node.status, Status::InProgress);
    assert_eq!(node.resolution.len(), 2);
}

/// Strings that must survive a round trip through the editor and a YAML reader.
const TRICKY: &[&str] = &[
    "plain words",
    "yes",
    "No",
    "on",
    "off",
    "true",
    "null",
    "~",
    "123",
    "1.5",
    "1e3",
    "0x1F",
    "a: b",
    "a:b",
    "key: value: more",
    "trailing:",
    "",
    "a #b",
    "#leading hash",
    "- dash",
    "[x]",
    "{y}",
    "a, b",
    "*star",
    "&anchor",
    "!tag",
    "@at",
    "%pct",
    "tab\there",
    "two\nlines",
    "say \"hi\"",
    "it's",
    "  padded  ",
    "naïve café 設計図",
    "job:j-1",
    "question:q-1",
];

#[test]
fn tricky_strings_are_quoted_so_they_read_back_as_the_same_string() {
    let mut failures = Vec::new();
    for s in TRICKY {
        let mut fm = FrontMatterText::new("a: 1\n");
        fm.set("v", &YamlOut::str(*s));
        fm.set("m", &YamlOut::Map(vec![("k".into(), YamlOut::str(*s))]));
        let text = fm.render();
        let v = yaml_value(&text);
        if v["v"] != serde_yaml::Value::String((*s).into()) {
            failures.push(format!("scalar {s:?} -> {:?}", v["v"]));
        }
        if v["m"]["k"] != serde_yaml::Value::String((*s).into()) {
            failures.push(format!("map value {s:?} -> {:?}", v["m"]["k"]));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn tricky_strings_inside_a_list_read_back_as_the_same_strings() {
    let mut failures = Vec::new();
    for s in TRICKY {
        let mut fm = FrontMatterText::new("a: 1\n");
        fm.set("l", &YamlOut::strs([*s, "after"]));
        let v = yaml_value(&fm.render());
        let want = serde_yaml::Value::Sequence(vec![
            serde_yaml::Value::String((*s).into()),
            serde_yaml::Value::String("after".into()),
        ]);
        if v["l"] != want {
            failures.push(format!("{s:?} -> {:?}", v["l"]));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn strings_other_yaml_readers_would_turn_into_booleans_numbers_or_null_are_not_written_bare() {
    for s in [
        "yes", "no", "on", "off", "true", "false", "null", "~", "123", "1.5", "",
    ] {
        let mut fm = FrontMatterText::new("a: 1\n");
        fm.set("v", &YamlOut::str(s));
        let raw = fm.get_raw("v").unwrap();
        let bare = format!("v: {s}");
        assert_ne!(raw.trim_end(), bare.trim_end(), "{s:?} written bare");
        assert!(
            raw.contains('"') || raw.contains('\''),
            "{s:?} not quoted: {raw}"
        );
    }
}

#[test]
fn non_string_values_read_back_as_their_own_type() {
    let mut fm = FrontMatterText::new("a: 1\n");
    fm.set("i", &YamlOut::Int(-42));
    fm.set("b", &YamlOut::Bool(true));
    fm.set("n", &YamlOut::Null);
    fm.set("d", &YamlOut::Date(date(2026, 12, 22)));
    fm.set("e", &YamlOut::List(vec![]));
    let v = yaml_value(&fm.render());
    assert_eq!(v["i"].as_i64(), Some(-42));
    assert_eq!(v["b"].as_bool(), Some(true));
    assert!(v["n"].is_null());
    assert_eq!(v["d"], serde_yaml::Value::String("2026-12-22".into()));
    assert_eq!(v["e"], serde_yaml::Value::Sequence(vec![]));
}

#[test]
fn editing_the_updated_date_leaves_the_file_a_valid_node() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "valid-child-task.md");
    rewrite(&path, |fm| {
        fm.set("updated", &YamlOut::Date(date(2026, 12, 22)))
    });
    assert_eq!(
        parse_bytes(&read(&path)).unwrap().updated,
        date(2026, 12, 22)
    );
}

#[test]
fn removing_a_key_drops_its_whole_entry_and_ignores_absent_keys() {
    let text = String::from_utf8(fixture("comments-unknown-blank.md")).unwrap();
    let fm = front_matter_of(text.as_bytes());

    let mut editor = FrontMatterText::new(&fm);
    editor.remove("after");
    editor.remove("no_such_key");
    // Blank separator lines are not pinned here; every other line must be.
    let non_blank = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(String::from)
            .collect()
    };
    assert_eq!(
        non_blank(&editor.render()),
        non_blank(&fm.replace("after:\n  - demo-widget.assembly\n", ""))
    );

    let mut untouched = FrontMatterText::new(&fm);
    untouched.remove("no_such_key");
    assert_eq!(untouched.render(), fm);
}

#[test]
fn get_raw_returns_a_keys_text_without_its_trailing_blank_lines() {
    let fm = front_matter_of(&fixture("comments-unknown-blank.md"));
    let editor = FrontMatterText::new(&fm);
    assert_eq!(
        editor.get_raw("after").as_deref(),
        Some("after:\n  - demo-widget.assembly")
    );
    assert_eq!(
        editor.get_raw("status").as_deref(),
        Some("status: framing # the operator flips this by hand")
    );
    assert_eq!(editor.get_raw("no_such_key"), None);
}

// ---------------------------------------------------------------------------
// L1-7  trailing comments survive; new keys go last
// ---------------------------------------------------------------------------

#[test]
fn a_trailing_comment_survives_setting_a_single_line_key() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "comments-unknown-blank.md");

    rewrite(&path, |fm| {
        fm.set("status", &YamlOut::str("ready"));
        fm.set("updated", &YamlOut::Date(date(2026, 12, 22)));
    });

    let fm = front_matter_of(&read(&path));
    let lines: Vec<&str> = fm.lines().collect();
    assert!(lines.contains(&"status: ready # the operator flips this by hand"));
    assert!(lines.contains(&"updated: 2026-12-22 # touched by hand"));
}

#[test]
fn a_hash_inside_quotes_is_not_mistaken_for_a_comment() {
    let mut fm = FrontMatterText::new(&front_matter_of(&fixture("comments-unknown-blank.md")));
    fm.set("x_hash_note", &YamlOut::str("replaced"));
    let text = fm.render();
    assert!(text.lines().any(|l| l == "x_hash_note: replaced"), "{text}");
    assert_eq!(yaml_value(&text)["x_hash_note"], "replaced");
}

#[test]
fn a_new_key_is_appended_after_every_existing_line() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "comments-unknown-blank.md");
    let before = front_matter_of(&read(&path));

    rewrite(&path, |fm| {
        fm.set("prs", &YamlOut::strs(["demo-org/demo-repo#7"]))
    });

    let after = front_matter_of(&read(&path));
    assert_eq!(after, format!("{before}prs: [demo-org/demo-repo#7]\n"));
}

#[test]
fn a_new_key_goes_after_trailing_blank_lines_and_a_missing_final_newline_is_supplied() {
    let mut fm = FrontMatterText::new("a: 1\n\n");
    fm.set("b", &YamlOut::Int(2));
    assert_eq!(fm.render(), "a: 1\n\nb: 2\n");

    let mut fm = FrontMatterText::new("a: 1");
    fm.set("b", &YamlOut::Int(2));
    assert_eq!(fm.render(), "a: 1\nb: 2\n");
}

// ---------------------------------------------------------------------------
// L1-8  conflict and no-op writes
// ---------------------------------------------------------------------------

#[test]
fn a_file_changed_between_read_and_write_is_a_conflict_and_the_other_change_is_kept() {
    type HandEdit = fn(&[u8]) -> Vec<u8>;
    let hand_edits: [HandEdit; 2] = [
        |b| [b, b"\nA paragraph added by hand.\n"].concat(),
        |b| {
            String::from_utf8_lossy(b)
                .replace("status: framing", "status: abandoned")
                .into_bytes()
        },
    ];
    for hand_edit in hand_edits {
        let dir = TempDir::new().unwrap();
        let path = copy_fixture(dir.path(), "comments-unknown-blank.md");
        let read_sha = sha_of(&path);
        let theirs = hand_edit(&read(&path));
        fs::write(&path, &theirs).unwrap();

        let err = rewrite_front_matter(&path, &read_sha, |fm| {
            fm.set("status", &YamlOut::str("ready"))
        })
        .unwrap_err();

        assert!(
            matches!(err, WriteError::Conflict { path: ref p } if *p == path),
            "{err:?}"
        );
        assert_eq!(
            read(&path),
            theirs,
            "the other writer's change must be kept"
        );
        assert_no_temp_files(dir.path());
    }
}

#[test]
fn prepending_to_a_file_changed_since_it_was_read_is_a_conflict_and_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "no-front-matter.md");
    let read_sha = sha_of(&path);
    let theirs = [read(&path).as_slice(), b"Added meanwhile.\n"].concat();
    fs::write(&path, &theirs).unwrap();

    let err = prepend_front_matter(&path, &read_sha, "node_id: demo-widget-notes\n").unwrap_err();

    assert!(matches!(err, WriteError::Conflict { .. }), "{err:?}");
    assert_eq!(read(&path), theirs);
    assert_no_temp_files(dir.path());
}

#[test]
fn an_edit_that_changes_nothing_is_unchanged_and_leaves_the_file_and_its_mtime_alone() {
    type Edit = fn(&mut FrontMatterText);
    let no_ops: [(&str, Edit); 4] = [
        ("set to the current value", |fm| {
            fm.set("status", &YamlOut::str("framing"))
        }),
        ("remove an absent key", |fm| fm.remove("no_such_key")),
        ("set a comment-carrying date to its current value", |fm| {
            fm.set("updated", &YamlOut::Date(date(2026, 12, 2)))
        }),
        ("do nothing", |_| {}),
    ];
    for (what, edit) in no_ops {
        let dir = TempDir::new().unwrap();
        let path = copy_fixture(dir.path(), "comments-unknown-blank.md");
        let before = read(&path);
        let old_mtime = backdate(&path);

        let outcome = rewrite_front_matter(&path, &sha_of(&path), edit).unwrap();

        assert_eq!(outcome, WriteOutcome::Unchanged, "{what}");
        assert_eq!(read(&path), before, "{what}");
        assert_eq!(mtime(&path), old_mtime, "{what}: mtime moved");
        assert_no_temp_files(dir.path());
    }
}

#[test]
fn a_real_edit_reports_the_hash_of_the_bytes_it_wrote() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "valid-root.md");
    let outcome = rewrite(&path, |fm| fm.set("status", &YamlOut::str("done")));
    assert_eq!(
        outcome,
        WriteOutcome::Written {
            after_sha256: sha_of(&path)
        }
    );
}

#[test]
fn rewriting_a_file_without_usable_front_matter_fails_and_leaves_it_alone() {
    let dir = TempDir::new().unwrap();
    let none = copy_fixture(dir.path(), "no-front-matter.md");
    let unclosed = copy_fixture(dir.path(), "unclosed-front-matter.md");
    let (none_before, unclosed_before) = (read(&none), read(&unclosed));

    let e1 = rewrite_front_matter(&none, &sha_of(&none), |fm| {
        fm.set("status", &YamlOut::str("done"))
    })
    .unwrap_err();
    let e2 = rewrite_front_matter(&unclosed, &sha_of(&unclosed), |fm| {
        fm.set("status", &YamlOut::str("done"))
    })
    .unwrap_err();

    assert!(matches!(e1, WriteError::NoFrontMatter { .. }), "{e1:?}");
    assert!(matches!(e2, WriteError::Unclosed { .. }), "{e2:?}");
    assert_eq!(read(&none), none_before);
    assert_eq!(read(&unclosed), unclosed_before);
}

#[test]
fn sha256_hex_is_lower_case_hex_of_the_bytes() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

// ---------------------------------------------------------------------------
// L1-9  changesets are all or none
// ---------------------------------------------------------------------------

#[test]
fn a_changeset_with_one_stale_edit_among_three_writes_no_file() {
    for stale in 0..3 {
        let (dir, files) = three_files();
        let originals: Vec<Vec<u8>> = files.iter().map(|p| read(p)).collect();
        let shas: Vec<String> = originals.iter().map(|b| sha256_hex(b)).collect();
        let mut theirs = originals[stale].clone();
        theirs.extend_from_slice(b"\nAdded by hand after the read.\n");
        fs::write(&files[stale], &theirs).unwrap();

        let cs = Changeset {
            ops: files
                .iter()
                .zip(&shas)
                .map(|(p, s)| set_status_op(p, s, "done"))
                .collect(),
        };
        let err = apply_changeset(&cs).unwrap_err();

        assert!(
            matches!(err, WriteError::Conflict { ref path } if *path == files[stale]),
            "stale={stale}: {err:?}"
        );
        for (i, p) in files.iter().enumerate() {
            let expected = if i == stale { &theirs } else { &originals[i] };
            assert_eq!(&read(p), expected, "stale={stale}, file {i}");
        }
        assert_no_temp_files(dir.path());
    }
}

#[test]
fn a_changeset_that_creates_a_file_that_already_exists_writes_nothing() {
    let (dir, files) = three_files();
    let before: Vec<Vec<u8>> = files.iter().map(|p| read(p)).collect();
    let fresh = dir.path().join("fresh/new.md");
    let cs = Changeset {
        ops: vec![
            set_status_op(&files[0], &sha256_hex(&before[0]), "done"),
            FileOp::Create {
                path: fresh.clone(),
                bytes: b"---\nnode_id: demo-widget-fresh\n---\n".to_vec(),
            },
            FileOp::Create {
                path: files[1].clone(),
                bytes: b"overwrites?".to_vec(),
            },
        ],
    };

    let err = apply_changeset(&cs).unwrap_err();

    assert!(
        matches!(err, WriteError::Exists { ref path } if *path == files[1]),
        "{err:?}"
    );
    for (p, b) in files.iter().zip(&before) {
        assert_eq!(&read(p), b);
    }
    assert!(!fresh.exists(), "no file of a refused changeset is created");
    assert_no_temp_files(dir.path());
}

#[test]
fn a_changeset_naming_one_path_twice_is_refused_and_writes_nothing() {
    let (dir, files) = three_files();
    let before = read(&files[0]);
    let sha = sha256_hex(&before);
    let cs = Changeset {
        ops: vec![
            set_status_op(&files[0], &sha, "done"),
            set_status_op(&files[0], &sha, "ready"),
        ],
    };
    let err = apply_changeset(&cs).unwrap_err();
    assert!(matches!(err, WriteError::DuplicatePath { .. }), "{err:?}");
    assert_eq!(read(&files[0]), before);
    assert_no_temp_files(dir.path());
}

#[test]
fn a_valid_changeset_writes_every_file_and_reports_before_and_after_hashes() {
    let dir = TempDir::new().unwrap();
    let edited = copy_fixture(dir.path(), "valid-child-task.md");
    let notes = copy_fixture(dir.path(), "no-front-matter.md");
    let created = dir.path().join("nested/deeper/created.md");
    let edited_before = read(&edited);
    let notes_before = read(&notes);
    let created_bytes = fixture("valid-root.md");

    let cs = Changeset {
        ops: vec![
            FileOp::Create {
                path: created.clone(),
                bytes: created_bytes.clone(),
            },
            set_status_op(&edited, &sha256_hex(&edited_before), "in-progress"),
            FileOp::Prepend {
                path: notes.clone(),
                read_sha256: sha256_hex(&notes_before),
                block: "node_id: demo-widget-notes\ntitle: Demo notes\n".into(),
            },
        ],
    };
    let applied = apply_changeset(&cs).expect("every op is valid");

    assert_eq!(applied.len(), 3);
    let report = |p: &Path| applied.iter().find(|a| a.path == p).expect("reported");

    assert_eq!(read(&created), created_bytes);
    assert_eq!(report(&created).before_sha256, None);
    assert_eq!(report(&created).after_sha256, sha256_hex(&created_bytes));

    let edited_after = read(&edited);
    assert_eq!(
        parse_bytes(&edited_after).unwrap().status,
        Status::InProgress
    );
    assert_eq!(body_of(&edited_after), body_of(&edited_before));
    assert_eq!(
        report(&edited).before_sha256.as_deref(),
        Some(sha256_hex(&edited_before).as_str())
    );
    assert_eq!(report(&edited).after_sha256, sha256_hex(&edited_after));

    let notes_after = read(&notes);
    assert!(notes_after.starts_with(b"---\nnode_id: demo-widget-notes\n"));
    assert!(notes_after.ends_with(&notes_before));
    assert_eq!(
        report(&notes).before_sha256.as_deref(),
        Some(sha256_hex(&notes_before).as_str())
    );
    assert_eq!(report(&notes).after_sha256, sha256_hex(&notes_after));
    assert_no_temp_files(dir.path());
}

#[test]
fn an_empty_changeset_is_a_no_op() {
    assert!(apply_changeset(&Changeset::default()).unwrap().is_empty());
}

#[test]
fn a_rename_that_fails_midway_restores_replaced_files_and_leaves_none_of_the_batch() {
    let (dir, files) = three_files();
    let originals: Vec<Vec<u8>> = files.iter().map(|p| read(p)).collect();
    let cs = Changeset {
        ops: files
            .iter()
            .zip(&originals)
            .map(|(p, b)| set_status_op(p, &sha256_hex(b), "done"))
            .collect(),
    };

    let err = apply_changeset_failing_rename_at(&cs, 1).unwrap_err();

    assert!(matches!(err, WriteError::Io { .. }), "{err:?}");
    for (p, b) in files.iter().zip(&originals) {
        assert_eq!(&read(p), b, "{}", p.display());
    }
    assert_no_temp_files(dir.path());
}

#[test]
fn a_rename_that_fails_midway_removes_files_the_batch_had_already_created() {
    let (dir, files) = three_files();
    let originals: Vec<Vec<u8>> = files.iter().map(|p| read(p)).collect();
    let created = dir.path().join("fresh/dir/created.md");
    let later_created = dir.path().join("fresh/later.md");
    let cs = Changeset {
        ops: vec![
            FileOp::Create {
                path: created.clone(),
                bytes: b"---\nnode_id: demo-widget-fresh\n---\n".to_vec(),
            },
            set_status_op(&files[0], &sha256_hex(&originals[0]), "done"),
            set_status_op(&files[1], &sha256_hex(&originals[1]), "done"),
            FileOp::Create {
                path: later_created.clone(),
                bytes: b"later".to_vec(),
            },
        ],
    };

    let err = apply_changeset_failing_rename_at(&cs, 2).unwrap_err();

    assert!(matches!(err, WriteError::Io { .. }), "{err:?}");
    assert!(!created.exists(), "created file must be removed");
    assert!(!later_created.exists());
    assert_eq!(read(&files[0]), originals[0], "replaced file restored");
    assert_eq!(read(&files[1]), originals[1]);
    assert_eq!(read(&files[2]), originals[2]);
    assert_no_temp_files(dir.path());
}

#[test]
fn a_failure_on_the_first_rename_leaves_everything_as_it_was() {
    let (dir, files) = three_files();
    let originals: Vec<Vec<u8>> = files.iter().map(|p| read(p)).collect();
    let cs = Changeset {
        ops: files
            .iter()
            .zip(&originals)
            .map(|(p, b)| set_status_op(p, &sha256_hex(b), "done"))
            .collect(),
    };
    assert!(apply_changeset_failing_rename_at(&cs, 0).is_err());
    for (p, b) in files.iter().zip(&originals) {
        assert_eq!(&read(p), b);
    }
    assert_no_temp_files(dir.path());
}

// ---------------------------------------------------------------------------
// L1-10  prepend and create
// ---------------------------------------------------------------------------

#[test]
fn prepend_front_matter_leaves_the_original_bytes_unchanged_after_the_new_closing_fence() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "no-front-matter.md");
    let original = read(&path);
    let block = "node_id: demo-widget-notes\ntitle: Demo notes\ngrain: goal\nstatus: framing\nparent_id: null\ncreated: 2026-12-22\nupdated: 2026-12-22\n";

    let outcome = prepend_front_matter(&path, &sha256_hex(&original), block).unwrap();

    let after = read(&path);
    assert_eq!(
        outcome,
        WriteOutcome::Written {
            after_sha256: sha256_hex(&after)
        }
    );
    assert_eq!(
        after,
        [b"---\n", block.as_bytes(), b"---\n", &original].concat()
    );
    assert_eq!(body_of(&after), original.as_slice());
    assert_eq!(parse_bytes(&after).unwrap().node_id, "demo-widget-notes");
    assert_no_temp_files(dir.path());
}

#[test]
fn prepend_front_matter_supplies_a_missing_final_newline_on_the_block() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "no-front-matter.md");
    let original = read(&path);

    prepend_front_matter(&path, &sha256_hex(&original), "node_id: demo-widget-notes").unwrap();

    let after = read(&path);
    assert!(after.starts_with(b"---\nnode_id: demo-widget-notes\n---\n# Demo widget scratch notes"));
    assert!(after.ends_with(&original));
}

#[test]
fn create_node_file_writes_fences_front_matter_and_body() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("demo-widget.md");

    create_node_file(
        &path,
        "node_id: demo-widget\ntitle: Demo\n",
        "# Demo\n\nBody ✓\n",
    )
    .unwrap();

    assert_eq!(
        read(&path),
        b"---\nnode_id: demo-widget\ntitle: Demo\n---\n# Demo\n\nBody \xE2\x9C\x93\n"
    );
}

#[test]
fn create_node_file_supplies_a_missing_final_newline_on_the_front_matter() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("demo-widget.md");
    create_node_file(&path, "node_id: demo-widget", "body\n").unwrap();
    assert_eq!(read(&path), b"---\nnode_id: demo-widget\n---\nbody\n");
}

#[test]
fn create_node_file_refuses_an_existing_path_and_leaves_it_untouched() {
    let dir = TempDir::new().unwrap();
    let path = copy_fixture(dir.path(), "valid-root.md");
    let before = read(&path);

    let err = create_node_file(&path, "node_id: other\n", "body\n").unwrap_err();

    assert!(
        matches!(err, WriteError::Exists { path: ref p } if *p == path),
        "{err:?}"
    );
    assert_eq!(read(&path), before);
}

#[test]
fn create_node_file_creates_missing_parent_directories() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("demo-widget/build-case/node.md");

    create_node_file(&path, "node_id: demo-widget.build-case\n", "").unwrap();

    assert!(path.is_file());
    assert_eq!(read(&path), b"---\nnode_id: demo-widget.build-case\n---\n");
    assert_no_temp_files(dir.path());
}

// ---------------------------------------------------------------------------
// L1-11  history log
// ---------------------------------------------------------------------------

fn entry(id: &str, i: usize) -> HistoryEntry {
    HistoryEntry::new(
        utc(2026, 12, 22, 15, 0, 0),
        id,
        "demo-tool",
        format!("change-{i}"),
    )
}

fn changes(entries: &[HistoryEntry]) -> Vec<String> {
    entries.iter().map(|e| e.change.clone()).collect()
}

fn stored_lines(log: &HistoryLog) -> Vec<serde_json::Value> {
    fs::read_to_string(log.path())
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[test]
fn recent_returns_the_newest_twenty_entries_for_one_id_newest_first() {
    let dir = TempDir::new().unwrap();
    let log = HistoryLog::open(dir.path()).unwrap();
    for i in 0..25 {
        log.append(&entry("demo-widget", i)).unwrap();
        log.append(&entry("demo-widget.other", i)).unwrap();
    }

    let got = log.recent("demo-widget", 20).unwrap();

    let want: Vec<String> = (5..25).rev().map(|i| format!("change-{i}")).collect();
    assert_eq!(changes(&got), want);
    assert!(got.iter().all(|e| e.node_id == "demo-widget"));
}

#[test]
fn recent_honours_a_smaller_n_and_returns_nothing_for_an_unknown_id_or_a_fresh_log() {
    let dir = TempDir::new().unwrap();
    let log = HistoryLog::open(dir.path().join("not/yet/there")).unwrap();
    assert!(log.recent("demo-widget", 20).unwrap().is_empty());

    for i in 0..5 {
        log.append(&entry("demo-widget", i)).unwrap();
    }
    assert_eq!(
        changes(&log.recent("demo-widget", 2).unwrap()),
        ["change-4", "change-3"]
    );
    assert!(log.recent("demo-widget.none", 20).unwrap().is_empty());
}

#[test]
fn the_log_survives_being_reopened() {
    let dir = TempDir::new().unwrap();
    HistoryLog::open(dir.path())
        .unwrap()
        .append(&entry("demo-widget", 1))
        .unwrap();
    let log = HistoryLog::open(dir.path()).unwrap();
    log.append(&entry("demo-widget", 2)).unwrap();
    assert_eq!(
        changes(&log.recent("demo-widget", 20).unwrap()),
        ["change-2", "change-1"]
    );
}

#[test]
fn a_log_under_its_limit_keeps_every_entry() {
    let dir = TempDir::new().unwrap();
    let log = HistoryLog::open(dir.path()).unwrap();
    for i in 0..30 {
        log.append(&entry("demo-widget", i)).unwrap();
    }
    assert_eq!(stored_lines(&log).len(), 30);
}

#[test]
fn compaction_keeps_the_newest_twenty_entries_per_id() {
    let dir = TempDir::new().unwrap();
    let log = HistoryLog::open_with_limit(dir.path(), 1).unwrap();
    for i in 0..30 {
        log.append(&entry("demo-widget", i)).unwrap();
        if i % 2 == 0 {
            log.append(&entry("demo-widget.busy", i)).unwrap();
        }
        if i < 3 {
            log.append(&entry("demo-widget.quiet", i)).unwrap();
        }
    }

    let stored = stored_lines(&log);
    let count = |id: &str| stored.iter().filter(|l| l["node_id"] == id).count();
    assert_eq!(count("demo-widget"), 20);
    assert_eq!(
        count("demo-widget.busy"),
        15,
        "ids under twenty are kept whole"
    );
    assert_eq!(count("demo-widget.quiet"), 3);

    let want: Vec<String> = (10..30).rev().map(|i| format!("change-{i}")).collect();
    assert_eq!(changes(&log.recent("demo-widget", 100).unwrap()), want);
    assert_eq!(
        changes(&log.recent("demo-widget.quiet", 100).unwrap()),
        ["change-2", "change-1", "change-0"]
    );
}

#[test]
fn malformed_lines_in_the_log_are_skipped() {
    let dir = TempDir::new().unwrap();
    let log = HistoryLog::open(dir.path()).unwrap();
    log.append(&entry("demo-widget", 0)).unwrap();
    log.append(&entry("demo-widget", 1)).unwrap();
    {
        let mut raw = fs::OpenOptions::new()
            .append(true)
            .open(log.path())
            .unwrap();
        raw.write_all(b"this is not json\n").unwrap();
        raw.write_all(b"{\"at\": \"truncated\n").unwrap();
        raw.write_all(b"\n").unwrap();
        raw.write_all(b"{\"unrelated\": 1}\n").unwrap();
        raw.write_all(b"\xff\xfe\n").unwrap();
    }
    log.append(&entry("demo-widget", 2)).unwrap();

    assert_eq!(
        changes(&log.recent("demo-widget", 20).unwrap()),
        ["change-2", "change-1", "change-0"]
    );
}

#[test]
fn compacting_a_log_with_malformed_lines_keeps_its_valid_entries() {
    let dir = TempDir::new().unwrap();
    let log = HistoryLog::open_with_limit(dir.path(), 1).unwrap();
    fs::write(log.path(), b"garbage\n{\"unrelated\": 1}\n").unwrap();
    for i in 0..3 {
        log.append(&entry("demo-widget", i)).unwrap();
    }
    assert_eq!(
        changes(&log.recent("demo-widget", 20).unwrap()),
        ["change-2", "change-1", "change-0"]
    );
}

#[test]
fn an_entry_is_one_json_line_stamped_in_chicago_time_with_optional_fields_omitted() {
    let dir = TempDir::new().unwrap();
    let log = HistoryLog::open(dir.path()).unwrap();
    log.append(&entry("demo-widget", 1)).unwrap();
    let mut with_extras = entry("demo-widget", 2);
    with_extras.reason = Some("operator asked".into());
    with_extras.forced = Some(true);
    log.append(&with_extras).unwrap();

    let raw = fs::read_to_string(log.path()).unwrap();
    assert_eq!(raw.lines().count(), 2);
    let stored = stored_lines(&log);

    let plain = stored[0].as_object().unwrap();
    let mut keys: Vec<&str> = plain.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["at", "by", "change", "node_id"]);
    assert_eq!(plain["at"], "2026-12-22T09:00:00-06:00");
    assert_eq!(plain["node_id"], "demo-widget");
    assert_eq!(plain["by"], "demo-tool");
    assert_eq!(plain["change"], "change-1");

    assert_eq!(stored[1]["reason"], "operator asked");
    assert_eq!(stored[1]["forced"], true);
}

// ---------------------------------------------------------------------------
// L1-12  Chicago clock
// ---------------------------------------------------------------------------

#[test]
fn today_central_of_a_late_evening_in_chicago_is_the_previous_utc_date() {
    assert_eq!(
        today_central(utc(2026, 12, 22, 3, 30, 0)),
        date(2026, 12, 21)
    );
}

#[test]
fn today_central_rolls_over_at_chicago_midnight_in_winter_and_summer() {
    assert_eq!(
        today_central(utc(2026, 12, 22, 5, 59, 59)),
        date(2026, 12, 21)
    );
    assert_eq!(
        today_central(utc(2026, 12, 22, 6, 0, 0)),
        date(2026, 12, 22)
    );
    assert_eq!(today_central(utc(2026, 7, 1, 4, 59, 59)), date(2026, 6, 30));
    assert_eq!(today_central(utc(2026, 7, 1, 5, 0, 0)), date(2026, 7, 1));
}

#[test]
fn rfc3339_central_carries_a_minus_six_offset_in_winter() {
    assert_eq!(
        rfc3339_central(utc(2026, 12, 22, 3, 30, 0)),
        "2026-12-21T21:30:00-06:00"
    );
}

#[test]
fn rfc3339_central_carries_a_minus_five_offset_in_summer() {
    assert_eq!(
        rfc3339_central(utc(2026, 7, 1, 17, 0, 0)),
        "2026-07-01T12:00:00-05:00"
    );
}

#[test]
fn rfc3339_central_follows_the_daylight_saving_changeovers() {
    assert_eq!(
        rfc3339_central(utc(2026, 3, 8, 7, 59, 59)),
        "2026-03-08T01:59:59-06:00"
    );
    assert_eq!(
        rfc3339_central(utc(2026, 3, 8, 8, 0, 0)),
        "2026-03-08T03:00:00-05:00"
    );
    assert_eq!(
        rfc3339_central(utc(2026, 11, 1, 6, 59, 59)),
        "2026-11-01T01:59:59-05:00"
    );
    assert_eq!(
        rfc3339_central(utc(2026, 11, 1, 7, 0, 0)),
        "2026-11-01T01:00:00-06:00"
    );
}

#[test]
fn rfc3339_central_has_whole_second_precision() {
    let now = utc(2026, 12, 22, 3, 30, 0) + chrono::Duration::milliseconds(789);
    assert_eq!(rfc3339_central(now), "2026-12-21T21:30:00-06:00");
}

#[test]
fn a_fixed_clock_always_returns_its_instant_and_the_system_clock_returns_now() {
    let fixed = FixedClock(utc(2026, 12, 22, 3, 30, 0));
    let clock: &dyn Clock = &fixed;
    assert_eq!(clock.now(), utc(2026, 12, 22, 3, 30, 0));
    assert_eq!(clock.now(), clock.now());

    let before = Utc::now();
    let now = SystemClock.now();
    let after = Utc::now();
    assert!(before <= now && now <= after);
}

// ---------------------------------------------------------------------------
// L1-13  settings
// ---------------------------------------------------------------------------

#[test]
fn default_settings_are_opus_two_dollars_a_step_twenty_five_a_run_three_parallel_eighty_thousand_tokens(
) {
    let s = LambertSettings::default();
    assert_eq!(s.framer_model, "opus");
    assert_eq!(s.framer_step_budget_usd, 2.0);
    assert_eq!(s.framer_run_budget_usd, 25.0);
    assert_eq!(s.framer_parallel_steps, 3);
    assert_eq!(s.framer_context_threshold_tokens, 80_000);
}

#[test]
fn an_empty_settings_table_deserialises_to_the_defaults() {
    let s: LambertSettings = serde_json::from_str("{}").unwrap();
    assert_eq!(s, LambertSettings::default());
}

#[test]
fn a_partial_settings_table_overrides_only_what_it_names() {
    let s: LambertSettings =
        serde_json::from_str(r#"{"framer_model": "sonnet", "framer_parallel_steps": 5}"#).unwrap();
    assert_eq!(s.framer_model, "sonnet");
    assert_eq!(s.framer_parallel_steps, 5);
    assert_eq!(
        LambertSettings {
            framer_model: "opus".into(),
            framer_parallel_steps: 3,
            ..s
        },
        LambertSettings::default()
    );
}

#[test]
fn default_job_plan_settings_name_no_repository_and_put_plans_under_dot_claude() {
    let s = LambertSettings::default().job_plan;
    assert_eq!(s, JobPlanSettings::default());
    assert_eq!(s.repo, "");
    assert_eq!(s.base_branch, "");
    assert_eq!(s.branch_prefix, "feat/");
    assert_eq!(s.plans_dir, ".claude/plans");
    assert!(s.rules.is_empty());
    assert_eq!(s.suggested_config, "");
}

#[test]
fn a_settings_table_written_before_job_plans_still_loads() {
    let s: LambertSettings = serde_json::from_str(
        r#"{"framer_model": "sonnet", "framer_step_budget_usd": 1.0,
            "framer_run_budget_usd": 9.0, "framer_parallel_steps": 2,
            "framer_context_threshold_tokens": 1000}"#,
    )
    .unwrap();
    assert_eq!(s.framer_model, "sonnet");
    assert_eq!(s.job_plan, JobPlanSettings::default());
}

#[test]
fn a_partial_job_plan_table_overrides_only_what_it_names() {
    let s: LambertSettings = serde_json::from_str(
        r#"{"job_plan": {"repo": "owner/repo", "rules": ["Keep it small."]}}"#,
    )
    .unwrap();
    assert_eq!(
        s.job_plan,
        JobPlanSettings {
            repo: "owner/repo".into(),
            rules: vec!["Keep it small.".into()],
            ..JobPlanSettings::default()
        }
    );
}

// ---------------------------------------------------------------------------
// Schema rules
// ---------------------------------------------------------------------------

#[test]
fn stamps_order_by_instant_and_a_date_is_its_chicago_midnight() {
    let d = Stamp::Date(date(2026, 12, 22));
    assert_eq!(d.instant(), utc(2026, 12, 22, 6, 0, 0));

    let midnight = at("2026-12-22T00:00:00-06:00");
    assert_eq!(d.cmp(&midnight), Ordering::Equal);
    assert_ne!(d, midnight, "equality stays structural");
    assert_eq!(d.cmp(&at("2026-12-22T06:00:00+00:00")), Ordering::Equal);

    assert!(at("2026-12-21T23:59:59-06:00") < d);
    assert!(d < at("2026-12-22T00:00:01-06:00"));

    // Summer midnight in Chicago is 05:00 UTC.
    let july = Stamp::Date(date(2026, 7, 1));
    assert_eq!(july.instant(), utc(2026, 7, 1, 5, 0, 0));
    assert_eq!(july.cmp(&at("2026-07-01T00:00:00-05:00")), Ordering::Equal);
    assert!(at("2026-06-30T23:59:59-05:00") < july);
}

#[test]
fn stamps_with_different_offsets_order_by_the_instant_not_the_wall_clock() {
    let wall_clock_later_but_earlier = at("2026-12-22T05:00:00+00:00");
    let wall_clock_earlier_but_later = at("2026-12-22T01:00:00-06:00");
    assert!(wall_clock_later_but_earlier < wall_clock_earlier_but_later);

    let mut stamps = vec![
        at("2026-12-23T00:00:00-06:00"),
        Stamp::Date(date(2026, 12, 22)),
        at("2026-12-21T12:00:00-06:00"),
        Stamp::Date(date(2026, 12, 24)),
    ];
    stamps.sort();
    assert_eq!(
        stamps,
        [
            at("2026-12-21T12:00:00-06:00"),
            Stamp::Date(date(2026, 12, 22)),
            at("2026-12-23T00:00:00-06:00"),
            Stamp::Date(date(2026, 12, 24)),
        ]
    );
}

#[test]
fn a_priority_of_none_sorts_after_someday_and_priorities_sort_high_to_someday() {
    assert!(Priority::sort_rank(None) > Priority::sort_rank(Some(Priority::Someday)));

    let mut all = vec![
        None,
        Some(Priority::Low),
        Some(Priority::Someday),
        Some(Priority::High),
        None,
        Some(Priority::Medium),
    ];
    all.sort_by_key(|p| Priority::sort_rank(*p));
    assert_eq!(
        all,
        [
            Some(Priority::High),
            Some(Priority::Medium),
            Some(Priority::Low),
            Some(Priority::Someday),
            None,
            None
        ]
    );
}

#[test]
fn only_done_and_abandoned_are_closed() {
    assert!(Status::Done.is_closed());
    assert!(Status::Abandoned.is_closed());
    for open in [
        Status::Framing,
        Status::Ready,
        Status::Blocked,
        Status::InProgress,
    ] {
        assert!(!open.is_closed(), "{open:?}");
    }
}

#[test]
fn lineage_with_a_session_id_and_event_index_defaults_its_epoch_to_zero() {
    let yaml = yaml_with(
        &front_matter_of(&fixture("valid-root.md")),
        "lineage:\n  session_id: s-demo-1\n  event_index: 7",
    );
    let node = parse(&yaml).unwrap();
    assert_eq!(
        node.lineage,
        Some(Lineage {
            session_id: "s-demo-1".into(),
            event_index: 7,
            epoch: 0
        })
    );
}

#[test]
fn lineage_keeps_an_explicit_epoch() {
    let yaml = yaml_with(
        &front_matter_of(&fixture("valid-root.md")),
        "lineage:\n  session_id: s-demo-1\n  event_index: 7\n  epoch: 3",
    );
    assert_eq!(parse(&yaml).unwrap().lineage.unwrap().epoch, 3);
}

#[test]
fn lineage_with_an_empty_session_id_is_invalid() {
    let yaml = yaml_with(
        &front_matter_of(&fixture("valid-root.md")),
        "lineage:\n  session_id: \"\"\n  event_index: 7",
    );
    let problems = parse(&yaml).unwrap_err();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].field, "lineage.session_id");
    assert_eq!(problems[0].code, ProblemCode::InvalidValue);
}

#[test]
fn lineage_without_a_session_id_is_missing_that_field() {
    let yaml = yaml_with(
        &front_matter_of(&fixture("valid-root.md")),
        "lineage:\n  event_index: 7",
    );
    let problems = parse(&yaml).unwrap_err();
    assert_eq!(
        problem(&problems, "lineage.session_id").code,
        ProblemCode::MissingField
    );
}

// ---------------------------------------------------------------------------
// The approach's estimate and the names it creates
// ---------------------------------------------------------------------------

/// A valid task whose approach ends with `more` and whose interfaces hold
/// `interfaces`.
fn task_with_approach(interfaces: &str, more: &str) -> String {
    format!(
        "node_id: demo.probe\ntitle: Probe\ngrain: task\nstatus: ready\nparent_id: demo\n\
         approach:\n  summary: Do the probe work.\n  commits_to: [one pass]\n  \
         touches: [src/a.rs]\n  interfaces:\n    changes: []\n    uses: []\n{interfaces}  \
         constraints_read: [demo]\n  committed_at: 2026-12-05\n{more}\
         done_when: The probe answers.\ncreated: 2026-12-03\nupdated: 2026-12-05\n"
    )
}

#[test]
fn an_approach_without_creates_or_an_estimate_reads_as_creating_nothing_and_unestimated() {
    let node = parse(&task_with_approach("", "")).expect("it loads");

    let approach = node.approach.as_ref().unwrap();
    assert!(approach.interfaces.creates.is_empty());
    assert_eq!(approach.estimated_lines, 0);
    let json = serde_json::to_value(&node).unwrap();
    let interfaces = &json["approach"]["interfaces"];
    assert!(interfaces.get("creates").is_none(), "{interfaces}");
}

#[test]
fn the_names_an_approach_creates_are_read_from_the_file_and_serialised() {
    let yaml = task_with_approach(
        "    creates: [\"Widget::new\", \"Widget::draw\"]\n",
        "  estimated_lines: 120\n",
    );

    let node = parse(&yaml).expect("it loads");

    let approach = node.approach.as_ref().unwrap();
    assert_eq!(approach.interfaces.creates, ["Widget::new", "Widget::draw"]);
    assert_eq!(approach.estimated_lines, 120);
    let json = serde_json::to_value(&node).unwrap();
    assert_eq!(
        json["approach"]["interfaces"]["creates"],
        serde_json::json!(["Widget::new", "Widget::draw"])
    );
}

#[test]
fn an_estimate_too_large_for_32_bits_loads_as_the_largest_and_fails_the_gate() {
    // Truncated to 32 bits these are 100 and 0.
    for stored in ["4294967396", "4294967296"] {
        let yaml = task_with_approach("", &format!("  estimated_lines: {stored}\n"));

        let node = parse(&yaml).unwrap_or_else(|p| panic!("{stored} must load: {p:?}"));

        let approach = node.approach.as_ref().unwrap();
        assert_eq!(approach.estimated_lines, u32::MAX, "{stored}");
        let report = lambert_core::gate::check(&node, false);
        assert!(!report.passes, "{stored}: {:?}", report.tests);
        assert!(report
            .tests
            .iter()
            .any(|t| t.test == "touches_count" && !t.ok));
    }
}

#[test]
fn a_replaced_file_is_restored_when_a_later_rename_fails() {
    let (dir, files) = three_files();
    let originals: Vec<Vec<u8>> = files.iter().map(|p| read(p)).collect();
    let cs = Changeset {
        ops: vec![
            FileOp::Replace {
                path: files[0].clone(),
                read_sha256: sha256_hex(&originals[0]),
                bytes: b"replaced".to_vec(),
            },
            set_status_op(&files[1], &sha256_hex(&originals[1]), "done"),
        ],
    };

    let err = apply_changeset_failing_rename_at(&cs, 1).unwrap_err();

    assert!(matches!(err, WriteError::Io { .. }), "{err:?}");
    assert_eq!(read(&files[0]), originals[0]);
    assert_eq!(read(&files[1]), originals[1]);
    assert_no_temp_files(dir.path());
}

#[test]
fn a_file_changed_since_it_was_read_is_not_replaced() {
    let (_dir, files) = three_files();
    let original = read(&files[0]);
    let cs = Changeset {
        ops: vec![FileOp::Replace {
            path: files[0].clone(),
            read_sha256: sha256_hex(b"something else"),
            bytes: b"replaced".to_vec(),
        }],
    };

    let err = apply_changeset(&cs).unwrap_err();

    assert!(matches!(err, WriteError::Conflict { .. }), "{err:?}");
    assert_eq!(read(&files[0]), original);
}
