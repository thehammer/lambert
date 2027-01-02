//! Replay: the joins and warnings of a plan, worked out from stored pull
//! request facts without touching a file.
//!
//! `tests/fixtures/replay/` is a made-up delivery planner: its node files flat
//! in `nodes/`, one facts file for each pull request in `facts/`. Every test
//! lays a copy of them out in a temp dir.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use lambert_core::built::WarningKind;
use lambert_core::replay::{run, Replay};
use serde_json::Value;
use tempfile::TempDir;

const WINDOW: &str = "demo.routes.window";
const NOTICE: &str = "demo.alerts.notice";
const HOOK: &str = "link:any:onRouteClosed";

struct Copy {
    dir: TempDir,
}

impl Copy {
    fn new() -> Copy {
        let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/replay");
        let copy = Copy {
            dir: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(copy.facts()).unwrap();
        for entry in fs::read_dir(from.join("nodes")).unwrap() {
            let path = entry.unwrap().path();
            let id = path.file_stem().unwrap().to_str().unwrap().to_string();
            copy.node(&id, &fs::read_to_string(&path).unwrap());
        }
        for entry in fs::read_dir(from.join("facts")).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), copy.facts().join(entry.file_name())).unwrap();
        }
        copy
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("root")
    }

    fn facts(&self) -> PathBuf {
        self.dir.path().join("facts")
    }

    fn node(&self, id: &str, text: &str) {
        let folder = match id.split_once('.') {
            Some((root, _)) => self.root().join(".claude/lambert/nodes").join(root),
            None => self.root().join("docs/prds"),
        };
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(format!("{id}.md")), text).unwrap();
    }

    fn replay(&self, goal: Option<&str>) -> Replay {
        run(&self.root(), &self.facts(), goal).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Every file and folder of both folders.
    fn snapshot(&self) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                    out.insert(path, None);
                } else {
                    let bytes = fs::read(&path).unwrap();
                    out.insert(path, Some(bytes));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(self.dir.path(), &mut out);
        out
    }
}

fn url(number: u32) -> String {
    format!("https://example.test/owner/repo/pull/{number}")
}

#[test]
fn replay_reports_the_type_made_twice_and_the_unconnected_hook_but_no_rust_and_swift_pair() {
    let replay = Copy::new().replay(None);

    assert_eq!(replay.warnings.len(), 1, "{:?}", replay.warnings);
    let warning = &replay.warnings[0];
    assert!(matches!(warning.kind, WarningKind::AddedTwice));
    assert_eq!(warning.tasks, [NOTICE, WINDOW]);
    assert_eq!(warning.names.len(), 1);
    assert_eq!(warning.names[0].name, "DeliveryWindow");

    assert_eq!(replay.joins.len(), 1);
    assert_eq!(replay.joins[0].key, HOOK);
    assert!(!replay.joins[0].finished);
    assert!(
        replay.joins[0].line.contains("each side names the other"),
        "{}",
        replay.joins[0].line
    );

    let totals = &replay.totals;
    assert_eq!(
        (
            totals.joins,
            totals.warnings,
            totals.warned_names,
            totals.information,
            totals.not_checked,
            totals.unknown_nodes,
        ),
        (1, 1, 1, 0, 1, 0)
    );
}

#[test]
fn replay_lists_a_pr_with_no_patch_as_not_checked() {
    let replay = Copy::new().replay(None);

    assert_eq!(replay.not_checked.len(), 1);
    let unread = &replay.not_checked[0];
    assert_eq!(unread.url, url(15));
    assert_eq!(unread.node_id, "demo.app.cache");
    assert!(!unread.why.is_empty());
}

#[test]
fn replay_changes_no_file_and_adds_none_in_either_folder() {
    let copy = Copy::new();
    let before = copy.snapshot();

    let replay = copy.replay(None);
    replay.to_text();

    assert_eq!(copy.snapshot(), before);
}

#[test]
fn the_text_report_names_the_warning_the_join_and_the_pr_not_checked() {
    let replay = Copy::new().replay(None);

    let text = replay.to_text();

    assert!(text.contains(&replay.warnings[0].line), "{text}");
    assert!(text.contains(&replay.joins[0].line), "{text}");
    assert!(
        text.contains(&url(15)) || text.contains("demo.app.cache"),
        "{text}"
    );
}

#[test]
fn replay_of_one_goal_reports_only_what_has_a_task_or_a_side_under_it() {
    let copy = Copy::new();

    let app = copy.replay(Some("demo.app"));
    assert!(app.warnings.is_empty(), "{:?}", app.warnings);
    assert!(app.joins.is_empty());
    assert_eq!(app.not_checked.len(), 1);

    let routes = copy.replay(Some("demo.routes"));
    assert_eq!(routes.warnings.len(), 1);
    assert_eq!(routes.joins.len(), 1);
    assert!(routes.not_checked.is_empty());
}

#[test]
fn a_join_is_finished_in_replay_when_its_tasks_are_done_on_file() {
    let copy = Copy::new();
    for (id, status) in [
        ("demo.routes.a", "done"),
        ("demo.alerts.b", "done"),
        ("demo.routes.c", "done"),
        ("demo.alerts.d", "ready"),
    ] {
        let (parent, _) = id.rsplit_once('.').unwrap();
        let name = if id.ends_with('a') || id.ends_with('b') {
            "SharedClock"
        } else {
            "SharedBell"
        };
        copy.node(
            id,
            &format!(
                "---\nnode_id: {id}\ntitle: Probe {id}\ngrain: task\nstatus: {status}\n\
                 parent_id: {parent}\napproach:\n  summary: Do it.\n  commits_to: []\n  \
                 touches: [core/src/{name}.rs]\n  interfaces:\n    creates: [{name}]\n    \
                 changes: []\n    uses: []\n  constraints_read: []\n  committed_at: 2026-12-05\n\
                 done_when: It is done.\ncreated: 2026-12-03\nupdated: 2026-12-05\n---\n# {id}\n"
            ),
        );
    }

    let replay = copy.replay(None);

    let finished = |key: &str| {
        let found = replay.joins.iter().find(|j| j.key == key);
        found.unwrap_or_else(|| panic!("no join {key}")).finished
    };
    assert!(finished("made_twice:rust:SharedClock"));
    assert!(!finished("made_twice:rust:SharedBell"));
}

#[test]
fn a_facts_file_for_a_node_that_is_not_in_the_plan_is_listed_as_unknown() {
    let copy = Copy::new();
    let stray = format!(
        r#"{{"url":"{}","node_id":"demo.gone","status":"open","merged_at":null,"head":"abc","files":[]}}"#,
        url(99)
    );
    fs::write(copy.facts().join("pr-99.json"), stray).unwrap();

    let replay = copy.replay(None);

    assert_eq!(replay.totals.unknown_nodes, 1);
    assert_eq!(replay.unknown_nodes[0].url, url(99));
    assert_eq!(replay.unknown_nodes[0].node_id, "demo.gone");
}

#[test]
fn a_facts_file_that_cannot_be_read_is_an_error_naming_it() {
    let copy = Copy::new();
    fs::write(copy.facts().join("pr-broken.json"), "{ not json").unwrap();

    let error = match run(&copy.root(), &copy.facts(), None) {
        Ok(_) => panic!("a broken facts file was accepted"),
        Err(e) => e.to_string(),
    };

    assert!(error.contains("pr-broken.json"), "{error}");
}

#[test]
fn a_renamed_file_that_was_also_edited_and_has_no_patch_is_not_checked() {
    let copy = Copy::new();
    let facts = |changes: u32| {
        format!(
            r#"{{"url":"{}","node_id":"demo.app.core","status":"open","head":"abc","files":[{{"filename":"core/src/b.rs","previous_filename":"core/src/a.rs","status":"renamed","changes":{changes}}}]}}"#,
            url(99)
        )
    };
    let unread = |changes: u32| {
        fs::write(copy.facts().join("pr-99.json"), facts(changes)).unwrap();
        copy.replay(None)
            .not_checked
            .iter()
            .any(|p| p.url == url(99))
    };

    assert!(unread(900));
    assert!(!unread(0), "a pure rename has nothing to read");
}

// ---------------------------------------------------------------------------
// Node files that took no part
// ---------------------------------------------------------------------------

fn facts_for(copy: &Copy, file: &str, number: u32, node_id: &str) {
    let facts = format!(
        r#"{{"url":"{}","node_id":"{node_id}","status":"open","head":"abc","files":[]}}"#,
        url(number)
    );
    fs::write(copy.facts().join(file), facts).unwrap();
}

/// A task whose parent goal has no file.
fn add_cut_off_task(copy: &Copy) {
    copy.node(
        "demo.lost.task",
        "---\nnode_id: demo.lost.task\ntitle: Probe\ngrain: task\nstatus: ready\n\
         parent_id: demo.lost\napproach:\n  summary: Probe.\n  commits_to: []\n  touches: []\n  \
         interfaces:\n    creates: []\n    changes: []\n    uses: []\n  constraints_read: []\n  \
         committed_at: 2026-12-05\ndone_when: The probe answers.\ncreated: 2026-12-03\n\
         updated: 2026-12-05\n---\n# Probe\n",
    );
}

/// A node file that does not parse.
fn add_broken_node(copy: &Copy) {
    copy.node("demo.app.broken", "no front matter here\n");
}

/// The replay's report as the JSON a caller reads.
fn json_of(replay: &Replay) -> Value {
    serde_json::to_value(replay).unwrap()
}

/// The file names listed as unread, sorted; each must be given a why.
#[track_caller]
fn unread_files(report: &Value) -> Vec<String> {
    let listed = report["unread_nodes"]
        .as_array()
        .unwrap_or_else(|| panic!("no `unread_nodes` list: {report}"));
    let mut names: Vec<String> = listed
        .iter()
        .map(|n| {
            assert!(
                n["why"].as_str().is_some_and(|w| !w.is_empty()),
                "no why: {n}"
            );
            let path = Path::new(n["path"].as_str().expect("a path"));
            path.file_name().unwrap().to_string_lossy().into_owned()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn replay_of_a_sound_plan_has_no_unread_node_and_no_pr_affected() {
    let report = json_of(&Copy::new().replay(None));

    assert_eq!(unread_files(&report), Vec::<String>::new());
    assert_eq!(report["totals"]["unread_nodes"], 0, "{report}");
    assert_eq!(report["totals"]["prs_affected"], 0, "{report}");
}

#[test]
fn replay_lists_each_node_file_that_does_not_parse_or_has_no_root() {
    let copy = Copy::new();
    add_broken_node(&copy);
    add_cut_off_task(&copy);

    let replay = copy.replay(None);

    let report = json_of(&replay);
    assert_eq!(
        unread_files(&report),
        ["demo.app.broken.md", "demo.lost.task.md"]
    );
    assert_eq!(report["totals"]["unread_nodes"], 2, "{report}");
    let text = replay.to_text();
    for name in ["demo.app.broken.md", "demo.lost.task.md"] {
        assert!(text.contains(name), "{name} is not in:\n{text}");
    }
}

#[test]
fn replay_lists_a_broken_goal_and_every_node_it_cuts_off_from_the_root() {
    let copy = Copy::new();
    copy.node("demo.app", "no front matter here\n");

    let report = json_of(&copy.replay(None));

    assert_eq!(
        unread_files(&report),
        [
            "demo.app.cache.md",
            "demo.app.core.md",
            "demo.app.md",
            "demo.app.screen.md",
        ]
    );
    assert_eq!(report["totals"]["unread_nodes"], 4, "{report}");
}

#[test]
fn replay_counts_each_pr_of_an_unread_node_once_and_no_other_pr() {
    let copy = Copy::new();
    add_broken_node(&copy);
    add_cut_off_task(&copy);
    // One PR on both unread nodes, and one more on the cut-off task.
    facts_for(&copy, "pr-97a.json", 97, "demo.lost.task");
    facts_for(&copy, "pr-97b.json", 97, "demo.app.broken");
    facts_for(&copy, "pr-98.json", 98, "demo.lost.task");

    let report = json_of(&copy.replay(None));

    assert_eq!(report["totals"]["prs_affected"], 2, "{report}");
}

#[test]
fn replay_says_a_pr_of_a_task_with_no_root_was_not_checked() {
    let copy = Copy::new();
    add_cut_off_task(&copy);
    facts_for(&copy, "pr-98.json", 98, "demo.lost.task");

    let replay = copy.replay(None);

    let unread = replay.not_checked.iter().find(|p| p.url == url(98));
    assert!(
        unread.is_some_and(|p| !p.why.is_empty()),
        "{:?}",
        replay.not_checked
    );
}

#[test]
fn replay_of_one_goal_still_lists_every_unread_node() {
    let copy = Copy::new();
    add_broken_node(&copy);
    add_cut_off_task(&copy);
    facts_for(&copy, "pr-98.json", 98, "demo.lost.task");

    let replay = copy.replay(Some("demo.routes"));

    let report = json_of(&replay);
    assert_eq!(
        unread_files(&report),
        ["demo.app.broken.md", "demo.lost.task.md"]
    );
    assert_eq!(report["totals"]["unread_nodes"], 2, "{report}");
    assert_eq!(report["totals"]["prs_affected"], 1, "{report}");
    assert!(replay.to_text().contains("demo.app.broken.md"));
}
