//! Built against planned: the names each pull request added, compared with the
//! plan and with the other pull requests of the same plan.
//!
//! Every test writes a tiny plan into a temp dir, scans it, and hands
//! `built::compare` the plan, made-up pull requests and the plan's joins.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::time::{Duration, Instant};

use common::{added_name, checked, pr_names, pr_url};
use lambert_core::built::{compare, Built, BuiltPr, CheckState, PrCheck, Warning, WarningKind};
use lambert_core::joins::{find, JoinState};
use lambert_core::pr_names::{read, ChangedFile, FileStatus, NameKind, PrName, PrNames};
use lambert_core::scan::Repository;
use lambert_core::sources::{PrNamesFact, PrStatus};
use lambert_core::tree::Tree;
use serde::Serialize;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Plans
// ---------------------------------------------------------------------------

/// A task; the goals above it are made from its id.
#[derive(Clone)]
struct T {
    id: String,
    touches: Vec<String>,
    creates: Vec<String>,
    changes: Vec<String>,
}

fn task(id: &str, file: &str) -> T {
    T {
        id: id.to_string(),
        touches: vec![file.to_string()],
        creates: Vec::new(),
        changes: Vec::new(),
    }
}

impl T {
    fn creates(mut self, names: &[&str]) -> T {
        self.creates = names.iter().map(|s| s.to_string()).collect();
        self
    }

    fn changes(mut self, names: &[&str]) -> T {
        self.changes = names.iter().map(|s| s.to_string()).collect();
        self
    }
}

fn node_text(id: &str, grain: &str, rest: &str) -> String {
    let parent = id.rsplit_once('.').map_or("null", |(p, _)| p);
    format!(
        "---\nnode_id: {id}\ntitle: Probe {id}\ngrain: {grain}\nstatus: ready\n\
         parent_id: {parent}\n{rest}created: 2026-12-03\nupdated: 2026-12-05\n---\n# {id}\n"
    )
}

fn plan(tasks: &[T]) -> Tree {
    damaged_plan(tasks, None)
}

/// The plan of `tasks`, with one node file then removed (`None`) or replaced by
/// other text.
fn damaged_plan(tasks: &[T], damage: Option<(&str, Option<&str>)>) -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let path_of = |id: &str| {
        let folder = match id.split_once('.') {
            Some((root, _)) => dir.path().join(".claude/lambert/nodes").join(root),
            None => dir.path().join("docs/prds"),
        };
        folder.join(format!("{id}.md"))
    };
    let write = |id: &str, text: String| {
        let path = path_of(id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    for t in tasks {
        let mut above = t.id.as_str();
        while let Some((goal, _)) = above.rsplit_once('.') {
            write(goal, node_text(goal, "goal", ""));
            above = goal;
        }
        let approach = format!(
            "approach:\n  summary: Do the probe work.\n  commits_to: []\n  touches: {}\n  \
             interfaces:\n    creates: {}\n    changes: {}\n    uses: []\n  \
             constraints_read: []\n  committed_at: 2026-12-05\ndone_when: The probe answers.\n",
            json!(t.touches),
            json!(t.creates),
            json!(t.changes),
        );
        write(&t.id, node_text(&t.id, "task", &approach));
    }
    match damage {
        Some((id, Some(text))) => write(id, text.to_string()),
        Some((id, None)) => fs::remove_file(path_of(id)).unwrap(),
        None => {}
    }
    let snap = Repository::new(dir.path().to_path_buf()).scan();
    if damage.is_none() {
        assert!(snap.unregistered.is_empty(), "{:?}", snap.unregistered);
    }
    Tree::build(&snap)
}

const LEDGER: &str = "demo.app.ledger";
const STORE: &str = "demo.sync.store";

fn ledger() -> T {
    task(LEDGER, "src/ledger.rs")
}

fn store() -> T {
    task(STORE, "src/store.rs")
}

// ---------------------------------------------------------------------------
// Pull requests
// ---------------------------------------------------------------------------

fn url(number: u32) -> String {
    pr_url("owner/repo", number)
}

/// An open pull request of `node_id`, read completely.
fn pr(node_id: &str, number: u32, names: PrNames) -> BuiltPr {
    BuiltPr {
        node_id: node_id.to_string(),
        url: url(number),
        status: PrStatus::Open,
        facts: checked(&format!("head-{number}"), names),
    }
}

fn nothing() -> PrNames {
    pr_names(Vec::new())
}

fn partial(mut names: PrNames) -> PrNames {
    names.partial = Some("one file came with no patch".to_string());
    names
}

fn a_type(name: &str, file: &str) -> PrName {
    added_name(NameKind::Type, name, file)
}

fn a_function(name: &str, file: &str) -> PrName {
    added_name(NameKind::Function, name, file)
}

fn a_text(text: &str, file: &str) -> PrName {
    added_name(NameKind::UiString, text, file)
}

/// `Ledger`, added in a Rust file.
fn ledger_type(file: &str) -> PrNames {
    pr_names(vec![a_type("Ledger", file)])
}

/// What is read from one file of these added lines.
fn from_patch(path: &str, status: FileStatus, lines: &[&str]) -> PrNames {
    let body: Vec<String> = lines.iter().map(|l| format!("+{l}")).collect();
    read(&[ChangedFile {
        path: path.to_string(),
        status,
        previous_path: None,
        patch: Some(format!("@@ -0,0 +1,{} @@\n{}", body.len(), body.join("\n"))),
    }])
}

// ---------------------------------------------------------------------------
// Reading answers
// ---------------------------------------------------------------------------

fn run(tree: &Tree, prs: &[BuiltPr]) -> Built {
    compare(tree, prs, &find(tree))
}

/// A value as its serialized string.
fn tag<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value).unwrap() {
        Value::String(s) => s,
        other => panic!("not a string: {other}"),
    }
}

#[track_caller]
fn only(built: &Built) -> &Warning {
    assert_eq!(built.warnings.len(), 1, "{:?}", built.warnings);
    &built.warnings[0]
}

#[track_caller]
fn quiet(built: &Built) {
    assert!(built.warnings.is_empty(), "{:?}", built.warnings);
}

/// The warning's names as `(kind, name)`, in the order given.
fn named(warning: &Warning) -> Vec<(Option<String>, String)> {
    warning
        .names
        .iter()
        .map(|n| (n.kind.as_ref().map(tag), n.name.clone()))
        .collect()
}

fn some(kind: &str, name: &str) -> (Option<String>, String) {
    (Some(kind.to_string()), name.to_string())
}

fn numbers(warning: &Warning) -> BTreeSet<Option<u64>> {
    warning.prs.iter().map(|p| p.number).collect()
}

#[track_caller]
fn check_of(built: &Built, number: u32) -> &PrCheck {
    built
        .checks
        .get(&url(number))
        .unwrap_or_else(|| panic!("no check for PR {number}"))
}

// ---------------------------------------------------------------------------
// L6-1: added twice
// ---------------------------------------------------------------------------

#[test]
fn two_prs_of_different_tasks_that_add_one_type_are_one_warning_naming_both() {
    let tree = plan(&[ledger(), store()]);

    let built = run(
        &tree,
        &[
            pr(LEDGER, 1, ledger_type("src/ledger.rs")),
            pr(STORE, 2, ledger_type("src/store.rs")),
        ],
    );

    let warning = only(&built);
    assert!(matches!(warning.kind, WarningKind::AddedTwice));
    assert_eq!(warning.tasks, [LEDGER, STORE]);
    assert_eq!(numbers(warning), BTreeSet::from([Some(1), Some(2)]));
    assert_eq!(named(warning), [some("type", "Ledger")]);
    assert_eq!(warning.names[0].language.as_deref(), Some("rust"));
    let mut files = warning.names[0].files.clone();
    files.sort();
    assert_eq!(files, ["src/ledger.rs", "src/store.rs"]);
    assert_eq!(warning.state, JoinState::Open);
    assert!(warning.answer.is_none());
    assert!(warning.line.contains("Ledger"), "{}", warning.line);
    for number in [1, 2] {
        let check = check_of(&built, number);
        assert!(matches!(check.state, CheckState::Warnings));
        assert_eq!(check.warnings.len(), 1);
        assert_eq!(check.warnings[0].key, warning.key);
        assert_eq!(check.head, Some(format!("head-{number}")));
        assert!(!check.partial);
    }
}

// ---------------------------------------------------------------------------
// L6-2: planned elsewhere
// ---------------------------------------------------------------------------

#[test]
fn a_type_another_task_plans_is_reported_before_that_task_has_a_pr() {
    let tree = plan(&[ledger(), store().creates(&["Ledger"])]);

    let built = run(&tree, &[pr(LEDGER, 1, ledger_type("src/ledger.rs"))]);

    let warning = only(&built);
    assert!(matches!(warning.kind, WarningKind::PlannedElsewhere));
    assert_eq!(warning.tasks, [LEDGER, STORE]);
    assert_eq!(numbers(warning), BTreeSet::from([Some(1)]));
    assert_eq!(named(warning), [some("type", "Ledger")]);
    assert!(matches!(check_of(&built, 1).state, CheckState::Warnings));
    assert!(built.information.is_empty(), "{:?}", built.information);
}

#[test]
fn a_name_the_prs_own_task_also_lists_is_not_planned_elsewhere() {
    let tree = plan(&[ledger().creates(&["Ledger"]), store().creates(&["Ledger"])]);

    quiet(&run(&tree, &[pr(LEDGER, 1, ledger_type("src/ledger.rs"))]));
}

#[test]
fn in_a_plan_that_never_says_what_it_creates_a_listed_change_is_the_plan() {
    let tree = plan(&[ledger(), store().changes(&["Ledger"])]);

    let built = run(&tree, &[pr(LEDGER, 1, ledger_type("src/ledger.rs"))]);

    assert!(matches!(only(&built).kind, WarningKind::PlannedElsewhere));
}

#[test]
fn once_a_task_says_what_it_creates_another_tasks_listed_change_is_not_the_plan() {
    let tree = plan(&[ledger().creates(&["Shelf"]), store().changes(&["Ledger"])]);

    let names = pr_names(vec![
        a_type("Ledger", "src/ledger.rs"),
        a_type("Shelf", "src/ledger.rs"),
    ]);

    quiet(&run(&tree, &[pr(LEDGER, 1, names)]));
}

// ---------------------------------------------------------------------------
// L6-3: what is not compared
// ---------------------------------------------------------------------------

#[test]
fn one_name_added_in_rust_and_in_swift_is_not_a_warning() {
    let screen = "demo.app.screen";
    let tree = plan(&[ledger(), task(screen, "App/Ledger.swift")]);

    quiet(&run(
        &tree,
        &[
            pr(LEDGER, 1, ledger_type("src/ledger.rs")),
            pr(screen, 2, ledger_type("App/Ledger.swift")),
        ],
    ));
}

#[test]
fn a_rust_pr_does_not_take_a_name_that_a_swift_task_plans() {
    let screen = task("demo.app.screen", "App/Ledger.swift").creates(&["Ledger"]);
    let tree = plan(&[ledger(), screen]);

    quiet(&run(&tree, &[pr(LEDGER, 1, ledger_type("src/ledger.rs"))]));
}

#[test]
fn two_prs_of_one_task_are_never_compared() {
    let tree = plan(&[ledger()]);

    quiet(&run(
        &tree,
        &[
            pr(LEDGER, 1, ledger_type("src/ledger.rs")),
            pr(LEDGER, 2, ledger_type("src/ledger.rs")),
        ],
    ));
}

#[test]
fn prs_of_two_different_plans_are_never_compared() {
    let elsewhere = "other.app.ledger";
    let tree = plan(&[ledger(), task(elsewhere, "src/ledger.rs")]);

    quiet(&run(
        &tree,
        &[
            pr(LEDGER, 1, ledger_type("src/ledger.rs")),
            pr(elsewhere, 2, ledger_type("src/ledger.rs")),
        ],
    ));
}

#[test]
fn a_moved_name_and_a_name_in_test_code_give_no_warning() {
    let report = "demo.app.report";
    let tree = plan(&[ledger(), store(), task(report, "src/report.rs")]);
    let moved = read(&[ChangedFile {
        path: "src/store.rs".to_string(),
        status: FileStatus::Modified,
        previous_path: None,
        patch: Some("@@ -1,1 +1,1 @@\n-pub struct Ledger;\n+pub struct Ledger {}".to_string()),
    }]);
    let in_tests = from_patch(
        "tests/report.rs",
        FileStatus::Modified,
        &["pub struct Ledger;"],
    );

    quiet(&run(
        &tree,
        &[
            pr(LEDGER, 1, ledger_type("src/ledger.rs")),
            pr(STORE, 2, moved),
            pr(report, 3, in_tests),
        ],
    ));
}

#[test]
fn a_pr_closed_without_merging_is_left_out_and_not_checked() {
    let tree = plan(&[ledger(), store()]);
    let closed = BuiltPr {
        status: PrStatus::Closed,
        ..pr(STORE, 2, ledger_type("src/store.rs"))
    };

    let built = run(
        &tree,
        &[pr(LEDGER, 1, ledger_type("src/ledger.rs")), closed],
    );

    quiet(&built);
    let check = check_of(&built, 2);
    assert!(matches!(check.state, CheckState::NotChecked));
    assert!(check.why.as_deref().is_some_and(|w| !w.is_empty()));
}

// ---------------------------------------------------------------------------
// L6-4: a created name that never appeared
// ---------------------------------------------------------------------------

#[test]
fn a_created_name_that_none_of_the_tasks_prs_added_is_a_warning() {
    let tree = plan(&[ledger().creates(&["Ledger"])]);

    let built = run(&tree, &[pr(LEDGER, 1, nothing()), pr(LEDGER, 2, nothing())]);

    let warning = only(&built);
    assert!(matches!(warning.kind, WarningKind::NeverAppeared));
    assert_eq!(warning.tasks, [LEDGER]);
    assert_eq!(numbers(warning), BTreeSet::from([Some(1), Some(2)]));
    assert_eq!(named(warning), [(None, "Ledger".to_string())]);
}

#[test]
fn a_created_name_is_enough_in_any_one_of_the_tasks_prs() {
    let tree = plan(&[ledger().creates(&["Ledger"])]);

    quiet(&run(
        &tree,
        &[
            pr(LEDGER, 1, nothing()),
            pr(LEDGER, 2, ledger_type("src/ledger.rs")),
        ],
    ));
}

#[test]
fn nothing_is_called_missing_while_a_pr_of_the_task_is_not_read_completely() {
    let tree = plan(&[ledger().creates(&["Ledger"])]);
    let unread = BuiltPr {
        facts: PrNamesFact::NotChecked {
            why: "not fetched yet".to_string(),
        },
        ..pr(LEDGER, 2, nothing())
    };

    for second in [pr(LEDGER, 2, partial(nothing())), unread] {
        quiet(&run(&tree, &[pr(LEDGER, 1, nothing()), second]));
    }
}

#[test]
fn a_created_name_that_appears_only_inside_another_type_is_not_missing() {
    for (path, lines) in [
        (
            "App/Shelf.swift",
            ["struct Shelf {", "    enum Ledger {}", "}"],
        ),
        (
            "src/shelf.rs",
            ["pub struct Shelf {", "    entries: Vec<Ledger>,", "}"],
        ),
    ] {
        let tree = plan(&[task(LEDGER, path).creates(&["Ledger"])]);
        let names = from_patch(path, FileStatus::Modified, &lines);

        quiet(&run(&tree, &[pr(LEDGER, 1, names)]));
    }
}

#[test]
fn a_dotted_or_qualified_created_name_is_looked_for_by_its_last_part() {
    let tree = plan(&[ledger().creates(&["Archive.ledger_total", "archive::Shelf"])]);
    let names = from_patch(
        "src/ledger.rs",
        FileStatus::Modified,
        &["    pub ledger_total: u64,", "    shelf: Shelf,"],
    );

    quiet(&run(&tree, &[pr(LEDGER, 1, names)]));
}

// ---------------------------------------------------------------------------
// L6-5: every kind can be added twice
// ---------------------------------------------------------------------------

#[test]
fn every_kind_of_name_read_from_two_tasks_patches_is_a_warning() {
    use FileStatus::{Added, Modified};
    let cases: [(&str, &str, FileStatus, &str, &str, &str); 5] = [
        (
            "type",
            "Ledger",
            Modified,
            "src/a.rs",
            "src/b.rs",
            "pub struct Ledger;",
        ),
        (
            "function",
            "loadArchive",
            Modified,
            "App/A.swift",
            "App/B.swift",
            "func loadArchive() {}",
        ),
        (
            "file",
            "web/shelf.ts",
            Added,
            "web/shelf.ts",
            "web/shelf.ts",
            "const a = 1;",
        ),
        (
            "ui_string",
            "Could not save the shelf",
            Modified,
            "App/A.swift",
            "App/B.swift",
            "    Text(\"Could not save the shelf\")",
        ),
        (
            "setting",
            "SHELF_CACHE_DIR",
            Modified,
            "src/a.rs",
            "src/b.rs",
            "    let d = std::env::var(\"SHELF_CACHE_DIR\");",
        ),
    ];
    for (kind, name, status, first, second, line) in cases {
        let tree = plan(&[task(LEDGER, first), task(STORE, second)]);

        let built = run(
            &tree,
            &[
                pr(LEDGER, 1, from_patch(first, status, &[line])),
                pr(STORE, 2, from_patch(second, status, &[line])),
            ],
        );

        let warning = only(&built);
        assert!(matches!(warning.kind, WarningKind::AddedTwice), "{kind}");
        assert_eq!(named(warning), [some(kind, name)], "{kind}");
    }
}

#[test]
fn a_one_word_function_is_warned_neither_as_added_twice_nor_as_planned_elsewhere() {
    let report = "demo.app.report";
    let tree = plan(&[
        ledger(),
        store(),
        task(report, "src/report.rs").creates(&["load"]),
    ]);
    let load = |file: &str| pr_names(vec![a_function("load", file)]);

    quiet(&run(
        &tree,
        &[
            pr(LEDGER, 1, load("src/ledger.rs")),
            pr(STORE, 2, load("src/store.rs")),
        ],
    ));
}

#[test]
fn a_ui_string_is_the_same_text_whatever_its_case_and_ending_punctuation() {
    let tree = plan(&[
        task(LEDGER, "App/Ledger.swift"),
        task(STORE, "App/Store.swift"),
    ]);
    let says = |text: &str, file: &str| pr_names(vec![a_text(text, file)]);

    let built = run(
        &tree,
        &[
            pr(
                LEDGER,
                1,
                says("Could not save the shelf.", "App/Ledger.swift"),
            ),
            pr(
                STORE,
                2,
                says("Could Not Save The Shelf", "App/Store.swift"),
            ),
        ],
    );

    assert!(matches!(only(&built).kind, WarningKind::AddedTwice));
}

#[test]
fn two_new_files_of_one_file_name_in_different_folders_are_not_a_warning() {
    let tree = plan(&[ledger(), store()]);
    let adds = |path: &str| pr_names(vec![added_name(NameKind::File, path, path)]);

    quiet(&run(
        &tree,
        &[
            pr(LEDGER, 1, adds("src/ledger/mod.rs")),
            pr(STORE, 2, adds("src/store/mod.rs")),
        ],
    ));
}

// ---------------------------------------------------------------------------
// L6-6: one warning for each pair of tasks
// ---------------------------------------------------------------------------

#[test]
fn two_prs_sharing_a_type_and_two_texts_are_one_warning_with_three_names() {
    let tree = plan(&[
        task(LEDGER, "App/Ledger.swift"),
        task(STORE, "App/Store.swift"),
    ]);
    let shared = |file: &str| {
        pr_names(vec![
            a_text("Could not save the shelf", file),
            a_text("Pull down to refresh", file),
            a_type("Ledger", file),
        ])
    };

    let built = run(
        &tree,
        &[
            pr(LEDGER, 1, shared("App/Ledger.swift")),
            pr(STORE, 2, shared("App/Store.swift")),
        ],
    );

    let warning = only(&built);
    assert_eq!(warning.names.len(), 3, "{:?}", warning.names);
    assert_eq!(named(warning)[0], some("type", "Ledger"));
    let line = warning.line.to_lowercase();
    assert!(!line.contains("could not save"), "{line}");
    assert!(!line.contains("pull down"), "{line}");
}

#[test]
fn a_pair_with_a_planned_name_and_a_doubly_added_one_is_one_warning_of_added_twice() {
    let tree = plan(&[ledger(), store().creates(&["Shelf"])]);
    let first = pr_names(vec![
        a_type("Shelf", "src/ledger.rs"),
        a_type("Ledger", "src/ledger.rs"),
    ]);
    let second = pr_names(vec![a_type("Ledger", "src/store.rs")]);

    let built = run(&tree, &[pr(LEDGER, 1, first), pr(STORE, 2, second)]);

    // `Shelf` is planned by the other task, whose PR also did not add it.
    let pair: Vec<&Warning> = built
        .warnings
        .iter()
        .filter(|w| w.tasks.len() == 2)
        .collect();
    assert_eq!(pair.len(), 1, "{:?}", built.warnings);
    assert!(matches!(pair[0].kind, WarningKind::AddedTwice));
    let mut names = named(pair[0]);
    names.sort();
    assert_eq!(names, [some("type", "Ledger"), some("type", "Shelf")]);
}

#[test]
fn a_warning_line_is_one_line_of_at_most_200_characters() {
    let tree = plan(&[ledger(), store()]);
    let many = |file: &str| {
        pr_names(
            (0..30)
                .map(|i| a_type(&format!("ExtraordinarilyLongShelfRecordName{i}"), file))
                .collect(),
        )
    };

    let built = run(
        &tree,
        &[
            pr(LEDGER, 1, many("src/ledger.rs")),
            pr(STORE, 2, many("src/store.rs")),
        ],
    );

    let line = &only(&built).line;
    assert!(!line.is_empty() && !line.contains('\n'), "{line}");
    assert!(line.chars().count() <= 200, "{line}");
}

// ---------------------------------------------------------------------------
// Information
// ---------------------------------------------------------------------------

#[test]
fn a_new_type_or_setting_nobody_declared_or_added_twice_is_information_only() {
    let tree = plan(&[ledger().creates(&["Ledger"])]);
    let names = pr_names(vec![
        a_type("Ledger", "src/ledger.rs"),
        a_type("Shelf", "src/ledger.rs"),
        added_name(NameKind::Setting, "SHELF_LIMIT", "src/ledger.rs"),
        a_function("load_shelf", "src/ledger.rs"),
    ]);

    let built = run(&tree, &[pr(LEDGER, 1, names)]);

    quiet(&built);
    let mut told: Vec<(String, String)> = built
        .information
        .iter()
        .map(|i| (tag(&i.kind), i.name.clone()))
        .collect();
    told.sort();
    assert_eq!(
        told,
        [
            ("setting".to_string(), "SHELF_LIMIT".to_string()),
            ("type".to_string(), "Shelf".to_string()),
        ]
    );
    assert!(built
        .information
        .iter()
        .all(|i| i.node_id == LEDGER && i.pr.number == Some(1)));
    assert!(matches!(check_of(&built, 1).state, CheckState::Clean));
}

// ---------------------------------------------------------------------------
// L6-7: not checked is never clean
// ---------------------------------------------------------------------------

#[test]
fn a_pr_with_no_facts_is_not_checked_and_says_why() {
    let tree = plan(&[ledger()]);
    let unread = BuiltPr {
        facts: PrNamesFact::NotChecked {
            why: "not fetched yet".to_string(),
        },
        ..pr(LEDGER, 1, nothing())
    };

    let built = run(&tree, &[unread]);

    let check = check_of(&built, 1);
    assert!(matches!(check.state, CheckState::NotChecked));
    assert!(
        check
            .why
            .as_deref()
            .is_some_and(|w| w.contains("not fetched yet")),
        "{:?}",
        check.why
    );
    assert_eq!(check.head, None);
}

#[test]
fn a_pr_read_in_part_with_nothing_found_is_not_checked_rather_than_clean() {
    let tree = plan(&[ledger()]);

    let built = run(&tree, &[pr(LEDGER, 1, partial(nothing()))]);

    let check = check_of(&built, 1);
    assert!(matches!(check.state, CheckState::NotChecked));
    assert!(check.why.as_deref().is_some_and(|w| !w.is_empty()));
    assert_eq!(check.head.as_deref(), Some("head-1"));
}

#[test]
fn a_pr_read_in_part_with_a_finding_warns_and_says_it_is_partial() {
    let tree = plan(&[ledger(), store().creates(&["Ledger"])]);

    let built = run(
        &tree,
        &[pr(LEDGER, 1, partial(ledger_type("src/ledger.rs")))],
    );

    let check = check_of(&built, 1);
    assert!(matches!(check.state, CheckState::Warnings));
    assert!(check.partial);
}

#[test]
fn a_pr_read_completely_with_nothing_wrong_is_clean_for_its_head() {
    let tree = plan(&[ledger()]);

    let built = run(&tree, &[pr(LEDGER, 1, nothing())]);

    let check = check_of(&built, 1);
    assert!(matches!(check.state, CheckState::Clean));
    assert!(check.warnings.is_empty());
    assert!(!check.partial);
    assert_eq!(check.head.as_deref(), Some("head-1"));
}

// ---------------------------------------------------------------------------
// L6-9: a check says which joins are open on its task
// ---------------------------------------------------------------------------

#[test]
fn a_check_lists_the_open_joins_on_the_prs_task_and_no_others() {
    let report = "demo.app.report";
    let tree = plan(&[
        ledger().creates(&["Ledger"]),
        store().creates(&["Ledger"]),
        task(report, "src/report.rs"),
    ]);

    let built = run(
        &tree,
        &[
            pr(LEDGER, 1, ledger_type("src/ledger.rs")),
            pr(report, 2, nothing()),
        ],
    );

    let held: Vec<&str> = check_of(&built, 1)
        .open_joins
        .iter()
        .map(|j| j.key.as_str())
        .collect();
    assert_eq!(held, ["made_twice:rust:Ledger"]);
    assert!(check_of(&built, 2).open_joins.is_empty());
}

// ---------------------------------------------------------------------------
// L6-10: fast enough to run on every read
// ---------------------------------------------------------------------------

#[test]
fn a_pr_is_compared_against_100_tasks_and_100_other_prs_in_under_a_second() {
    let id = |i: u32| format!("demo.g{}.t{i}", i / 10);
    let file = |i: u32| format!("src/w{i}.rs");
    let tasks: Vec<T> = (0..=100)
        .map(|i| task(&id(i), &file(i)).creates(&[&format!("Widget{i}")]))
        .collect();
    let tree = plan(&tasks);
    let mut prs: Vec<BuiltPr> = (0..100)
        .map(|i| {
            let mut all = vec![a_type(&format!("Widget{i}"), &file(i))];
            all.extend((0..30).map(|n| a_function(&format!("load_part_{i}_{n}"), &file(i))));
            let mut names = pr_names(all);
            names
                .added_words
                .extend((0..1_000).map(|n| format!("word_{i}_{n}")));
            pr(&id(i), i + 1, names)
        })
        .collect();
    prs.push(pr(
        &id(100),
        101,
        pr_names(vec![a_type("Widget0", &file(100))]),
    ));
    let joins = find(&tree);

    let mut took = Vec::new();
    while took.len() < 5 {
        let started = Instant::now();
        let built = compare(&tree, &prs, &joins);
        let elapsed = started.elapsed();
        assert!(!built.warnings.is_empty());
        if elapsed < Duration::from_secs(1) {
            return;
        }
        took.push(elapsed);
    }
    panic!("too slow each time: {took:?}");
}

#[test]
fn a_created_file_name_is_not_looked_for_as_a_word() {
    let tree = plan(&[ledger().creates(&["shelf.toml", "ShelfView.swift"])]);

    quiet(&run(&tree, &[pr(LEDGER, 1, nothing())]));
}

// ---------------------------------------------------------------------------
// A PR that was compared with nothing is never clean
// ---------------------------------------------------------------------------

#[track_caller]
fn assert_not_checked(built: &Built, number: u32, what: &str) {
    let check = check_of(built, number);
    assert!(
        matches!(check.state, CheckState::NotChecked),
        "{what}: PR {number} is {:?}",
        check.state
    );
    assert!(
        check.why.as_deref().is_some_and(|w| !w.is_empty()),
        "{what}: PR {number} says no why"
    );
}

/// Both tasks' PRs added `Ledger`, which would be a warning had they been
/// compared.
fn assert_cut_off_from_the_root(damage: (&str, Option<&str>), what: &str) {
    let report = "demo.app.report";
    let tree = damaged_plan(&[ledger(), task(report, "src/report.rs")], Some(damage));

    let built = run(
        &tree,
        &[
            pr(LEDGER, 1, ledger_type("src/ledger.rs")),
            pr(report, 2, ledger_type("src/report.rs")),
        ],
    );

    quiet(&built);
    assert_not_checked(&built, 1, what);
    assert_not_checked(&built, 2, what);
}

#[test]
fn a_pr_of_a_task_with_a_parent_node_file_missing_is_not_checked_and_says_why() {
    assert_cut_off_from_the_root(("demo.app", None), "the task's goal is missing");
    assert_cut_off_from_the_root(("demo", None), "the root is missing");
}

#[test]
fn a_pr_of_a_task_with_a_parent_node_file_that_does_not_parse_is_not_checked_and_says_why() {
    let broken = Some("no front matter here\n");
    assert_cut_off_from_the_root(("demo.app", broken), "the task's goal is broken");
    assert_cut_off_from_the_root(("demo", broken), "the root is broken");
}

#[test]
fn a_pr_linked_only_to_goals_is_not_checked_rather_than_clean() {
    let tree = plan(&[ledger(), store()]);

    let built = run(
        &tree,
        &[
            pr("demo.app", 1, ledger_type("src/ledger.rs")),
            pr("demo.app", 2, nothing()),
            pr("demo.sync", 2, nothing()),
        ],
    );

    assert_not_checked(&built, 1, "one goal");
    assert_not_checked(&built, 2, "two goals");
}

#[test]
fn a_pr_linked_to_a_task_as_well_as_a_goal_is_checked_as_the_tasks() {
    let tree = plan(&[ledger(), store()]);

    for goal in ["demo.app", "demo.sync"] {
        let built = run(&tree, &[pr(LEDGER, 1, nothing()), pr(goal, 1, nothing())]);

        let check = check_of(&built, 1);
        assert!(
            matches!(check.state, CheckState::Clean),
            "{goal}: {check:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// One name added by three or more tasks
// ---------------------------------------------------------------------------

const REPORT: &str = "demo.app.report";

fn report() -> T {
    task(REPORT, "src/report.rs")
}

#[test]
fn one_name_added_by_three_tasks_is_one_warning_listing_all_of_them_and_their_prs() {
    let tree = plan(&[ledger(), store(), report()]);

    let built = run(
        &tree,
        &[
            pr(LEDGER, 1, ledger_type("src/ledger.rs")),
            pr(STORE, 2, ledger_type("src/store.rs")),
            pr(REPORT, 3, ledger_type("src/report.rs")),
            pr(LEDGER, 4, ledger_type("src/ledger.rs")),
        ],
    );

    let warning = only(&built);
    assert!(matches!(warning.kind, WarningKind::AddedTwice));
    assert_eq!(warning.tasks, [LEDGER, REPORT, STORE]);
    assert_eq!(
        numbers(warning),
        BTreeSet::from([Some(1), Some(2), Some(3), Some(4)])
    );
    assert_eq!(named(warning), [some("type", "Ledger")]);
    let mut files = warning.names[0].files.clone();
    files.sort();
    assert_eq!(files, ["src/ledger.rs", "src/report.rs", "src/store.rs"]);
    assert!(warning.line.contains("Ledger"), "{}", warning.line);
    assert!(warning.line.chars().count() <= 200, "{}", warning.line);
    for number in [1, 2, 3, 4] {
        let check = check_of(&built, number);
        assert!(matches!(check.state, CheckState::Warnings), "PR {number}");
        assert_eq!(check.warnings.len(), 1, "PR {number}");
        assert_eq!(check.warnings[0].key, warning.key);
    }
}

#[test]
fn the_line_of_a_warning_about_many_tasks_still_names_the_name_within_200_characters() {
    let id = |i: u32| format!("demo.a-rather-long-goal-name-{i}.a-rather-long-task-name-{i}");
    let file = |i: u32| format!("src/w{i}.rs");
    let tasks: Vec<T> = (0..12).map(|i| task(&id(i), &file(i))).collect();
    let tree = plan(&tasks);
    let prs: Vec<BuiltPr> = (0..12)
        .map(|i| pr(&id(i), i + 1, ledger_type(&file(i))))
        .collect();

    let built = run(&tree, &prs);

    let warning = only(&built);
    assert_eq!(warning.tasks.len(), 12);
    assert_eq!(warning.prs.len(), 12);
    assert!(warning.line.contains("Ledger"), "{}", warning.line);
    assert!(!warning.line.contains('\n'), "{}", warning.line);
    assert!(warning.line.chars().count() <= 200, "{}", warning.line);
}

#[test]
fn a_ui_text_added_by_three_tasks_is_one_warning_whose_line_does_not_quote_it() {
    let files = ["App/Ledger.swift", "App/Store.swift", "App/Report.swift"];
    let tree = plan(&[
        task(LEDGER, files[0]),
        task(STORE, files[1]),
        task(REPORT, files[2]),
    ]);
    let says = |file: &str| pr_names(vec![a_text("Could not save the shelf", file)]);

    let built = run(
        &tree,
        &[
            pr(LEDGER, 1, says(files[0])),
            pr(STORE, 2, says(files[1])),
            pr(REPORT, 3, says(files[2])),
        ],
    );

    let warning = only(&built);
    assert_eq!(warning.tasks, [LEDGER, REPORT, STORE]);
    let line = warning.line.to_lowercase();
    assert!(!line.contains("could not save"), "{line}");
}

#[test]
fn a_pair_among_three_tasks_that_shares_another_name_has_its_own_warning_for_it() {
    let tree = plan(&[ledger(), store(), report()]);
    let both = |file: &str| pr_names(vec![a_type("Ledger", file), a_type("Shelf", file)]);

    let built = run(
        &tree,
        &[
            pr(LEDGER, 1, both("src/ledger.rs")),
            pr(STORE, 2, both("src/store.rs")),
            pr(REPORT, 3, ledger_type("src/report.rs")),
        ],
    );

    assert_eq!(built.warnings.len(), 2, "{:?}", built.warnings);
    let of = |tasks: usize| {
        built
            .warnings
            .iter()
            .find(|w| w.tasks.len() == tasks)
            .unwrap_or_else(|| panic!("no warning of {tasks} tasks: {:?}", built.warnings))
    };
    let (three, two) = (of(3), of(2));
    assert_eq!(named(three), [some("type", "Ledger")]);
    assert_eq!(two.tasks, [LEDGER, STORE]);
    assert_eq!(named(two), [some("type", "Shelf")]);
    assert_eq!(numbers(two), BTreeSet::from([Some(1), Some(2)]));
    assert!(matches!(two.kind, WarningKind::AddedTwice));
    assert_ne!(three.key, two.key);
    assert_eq!(check_of(&built, 1).warnings.len(), 2);
    assert_eq!(check_of(&built, 3).warnings.len(), 1);
}

// ---------------------------------------------------------------------------
// A listed change shared by several tasks is not one task's plan
// ---------------------------------------------------------------------------

#[test]
fn a_name_two_other_tasks_list_as_a_change_is_not_planned_elsewhere() {
    let changes = ["Ledger", "SHELF_LIMIT"];
    let tree = plan(&[
        ledger(),
        store().changes(&changes),
        report().changes(&changes),
    ]);
    let names = pr_names(vec![
        a_type("Ledger", "src/ledger.rs"),
        added_name(NameKind::Setting, "SHELF_LIMIT", "src/ledger.rs"),
    ]);

    let built = run(&tree, &[pr(LEDGER, 1, names)]);

    quiet(&built);
    assert!(matches!(check_of(&built, 1).state, CheckState::Clean));
}

#[test]
fn a_name_two_other_tasks_say_they_create_is_still_planned_elsewhere() {
    let tree = plan(&[
        ledger(),
        store().creates(&["Ledger"]),
        report().creates(&["Ledger"]),
    ]);

    let built = run(&tree, &[pr(LEDGER, 1, ledger_type("src/ledger.rs"))]);

    assert_eq!(built.warnings.len(), 2, "{:?}", built.warnings);
    assert!(built
        .warnings
        .iter()
        .all(|w| matches!(w.kind, WarningKind::PlannedElsewhere)));
}

// ---------------------------------------------------------------------------
// A created thing described in words is not looked for
// ---------------------------------------------------------------------------

#[test]
fn a_created_entry_written_as_prose_is_never_called_missing() {
    let tree = plan(&[ledger().creates(&[
        "a retry button on the offer screen",
        "the empty state of the offer list",
        "retry support for uploads (with backoff)",
    ])]);

    quiet(&run(&tree, &[pr(LEDGER, 1, nothing())]));
}

#[test]
fn a_created_code_name_is_still_looked_for_however_it_is_written() {
    for declared in [
        "Ledger",
        "Store::load_all",
        "load()",
        "load_all(ids, limit)",
        "Cache<K, V>",
        "Archive.ledger_total",
    ] {
        let tree = plan(&[ledger().creates(&[declared])]);

        let built = run(&tree, &[pr(LEDGER, 1, nothing())]);

        assert_eq!(built.warnings.len(), 1, "{declared}: {:?}", built.warnings);
        assert!(matches!(built.warnings[0].kind, WarningKind::NeverAppeared));
    }
}

#[test]
fn only_the_code_names_of_a_list_that_also_has_prose_are_called_missing() {
    let tree = plan(&[ledger().creates(&["a retry button on the offer screen", "Ledger"])]);

    let built = run(&tree, &[pr(LEDGER, 1, nothing())]);

    assert_eq!(named(only(&built)), [(None, "Ledger".to_string())]);
}
