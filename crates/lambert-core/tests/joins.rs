//! The finders of `lambert_core::joins`, stated as tests over synthetic plans
//! written to a temp dir, scanned and indexed.
//!
//! A join is a place where one task relies on another: a name two tasks both
//! make, or a statement that some other part of the plan is to connect, supply
//! or set something.

use std::collections::BTreeSet;
use std::fs;
use std::time::{Duration, Instant};

use lambert_core::joins::{busy_files, find, Join, JoinKind, JoinState, Work};
use lambert_core::scan::{Repository, Snapshot};
use lambert_core::schema::Priority;
use lambert_core::tree::Tree;
use serde_json::json;

// ---------------------------------------------------------------------------
// Plan builders
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct N {
    id: String,
    goal: bool,
    status: &'static str,
    after: Vec<String>,
    commits: Vec<String>,
    touches: Vec<String>,
    creates: Vec<String>,
    changes: Vec<String>,
    uses: Vec<String>,
    done_when: String,
    body: String,
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

impl N {
    fn goal(id: &str) -> N {
        N {
            id: id.to_string(),
            goal: true,
            status: "ready",
            after: Vec::new(),
            commits: Vec::new(),
            touches: Vec::new(),
            creates: Vec::new(),
            changes: Vec::new(),
            uses: Vec::new(),
            done_when: String::new(),
            body: String::new(),
        }
    }

    /// A task touching a Rust file named after itself.
    fn task(id: &str) -> N {
        N {
            goal: false,
            touches: vec![format!("src/{id}.rs")],
            done_when: "The probe answers.".to_string(),
            ..N::goal(id)
        }
    }

    fn status(mut self, status: &'static str) -> N {
        self.status = status;
        self
    }

    fn after(mut self, ids: &[&str]) -> N {
        self.after = strings(ids);
        self
    }

    fn says(mut self, lines: &[&str]) -> N {
        self.commits = strings(lines);
        self
    }

    fn touches(mut self, files: &[&str]) -> N {
        self.touches = strings(files);
        self
    }

    fn creates(mut self, names: &[&str]) -> N {
        self.creates = strings(names);
        self
    }

    fn changes(mut self, names: &[&str]) -> N {
        self.changes = strings(names);
        self
    }

    fn uses(mut self, names: &[&str]) -> N {
        self.uses = strings(names);
        self
    }

    fn done_when(mut self, text: &str) -> N {
        self.done_when = text.to_string();
        self
    }

    fn body(mut self, text: &str) -> N {
        self.body = text.to_string();
        self
    }

    fn text(&self) -> String {
        let parent = self.id.rsplit_once('.').map_or("null", |(p, _)| p);
        let grain = if self.goal { "goal" } else { "task" };
        let mut t = format!(
            "---\nnode_id: {}\ntitle: Probe {}\ngrain: {grain}\nstatus: {}\nparent_id: {parent}\n",
            self.id, self.id, self.status
        );
        if !self.after.is_empty() {
            t.push_str(&format!("after: {}\n", json!(self.after)));
        }
        let has_approach = !self.goal
            || !self.commits.is_empty()
            || !self.creates.is_empty()
            || !self.changes.is_empty();
        if has_approach {
            t.push_str(&format!(
                "approach:\n  summary: Do the probe work.\n  commits_to: {}\n  touches: {}\n  \
                 interfaces:\n    creates: {}\n    changes: {}\n    uses: {}\n  \
                 constraints_read: []\n  committed_at: 2026-12-05\n",
                json!(self.commits),
                json!(self.touches),
                json!(self.creates),
                json!(self.changes),
                json!(self.uses),
            ));
        }
        if !self.done_when.is_empty() {
            t.push_str(&format!("done_when: {}\n", json!(self.done_when)));
        }
        t.push_str(&format!(
            "created: 2026-12-03\nupdated: 2026-12-05\n---\n# Probe\n\n{}\n",
            self.body
        ));
        t
    }
}

fn tree(nodes: &[N]) -> Tree {
    Tree::build(&scanned(nodes))
}

/// The scan of a repository holding the root goal `demo` and `nodes`. A node in
/// `nodes` with the id `demo` replaces the plain root.
fn scanned(nodes: &[N]) -> Snapshot {
    let dir = tempfile::tempdir().unwrap();
    let prds = dir.path().join("docs/prds");
    let children = dir.path().join(".claude/lambert/nodes/demo");
    fs::create_dir_all(&prds).unwrap();
    fs::create_dir_all(&children).unwrap();
    fs::write(prds.join("demo.md"), N::goal("demo").text()).unwrap();
    for n in nodes {
        let folder = if n.id == "demo" { &prds } else { &children };
        fs::write(folder.join(format!("{}.md", n.id)), n.text()).unwrap();
    }
    let snap = Repository::new(dir.path().to_path_buf()).scan();
    assert!(snap.unregistered.is_empty(), "{:?}", snap.unregistered);
    snap
}

fn joins(nodes: &[N]) -> Vec<Join> {
    find(&tree(nodes))
}

fn keys(found: &[Join]) -> Vec<&str> {
    found.iter().map(|j| j.key.as_str()).collect()
}

fn only(nodes: &[N]) -> Join {
    let mut found = joins(nodes);
    assert_eq!(found.len(), 1, "one join expected: {:?}", keys(&found));
    found.remove(0)
}

#[track_caller]
fn quiet(nodes: &[N]) {
    let found = joins(nodes);
    assert!(found.is_empty(), "no join expected: {:?}", keys(&found));
}

/// Two goals at different depths, each with one maker of a name.
fn two_makers(a: N, b: N) -> Vec<N> {
    vec![
        N::goal("demo.ui"),
        a,
        N::goal("demo.net"),
        N::goal("demo.net.poll"),
        b,
    ]
}

fn panel() -> N {
    N::task("demo.ui.panel").creates(&["PanelState"])
}

fn store() -> N {
    N::task("demo.net.poll.store").creates(&["PanelState"])
}

/// A goal `demo.panel` that says something in `line`, and the goal
/// `demo.shell` with the given tasks.
fn asked(line: &str, shell_tasks: &[N]) -> Vec<N> {
    let mut nodes = vec![
        N::goal("demo.panel").says(&[line]),
        N::task("demo.panel.view"),
        N::goal("demo.shell"),
    ];
    nodes.extend_from_slice(shell_tasks);
    nodes
}

const SUPPLIES: &str = "demo.shell supplies the hook `onNeedsAccess`";

fn menu() -> N {
    N::task("demo.shell.menu")
}

// ---------------------------------------------------------------------------
// L5-1: made twice
// ---------------------------------------------------------------------------

#[test]
fn two_tasks_in_different_goals_that_make_one_name_are_one_open_join_naming_both() {
    let join = only(&two_makers(panel(), store()));

    assert_eq!(join.key, "made_twice:rust:PanelState");
    assert!(matches!(join.kind, JoinKind::MadeTwice));
    assert!(matches!(join.state, JoinState::Open));
    assert!(join.state.is_open());
    assert_eq!(join.names, strings(&["PanelState"]));
    assert_eq!(
        join.sides,
        strings(&["demo.net.poll.store", "demo.ui.panel"])
    );
    assert!(!join.line.trim().is_empty() && !join.line.contains('\n'));
}

#[test]
fn a_name_made_twice_is_still_a_join_when_one_goal_comes_after_the_other() {
    let mut nodes = two_makers(panel(), store());
    nodes[2] = N::goal("demo.net").after(&["demo.ui"]);

    assert_eq!(keys(&joins(&nodes)), ["made_twice:rust:PanelState"]);
}

#[test]
fn three_makers_of_one_name_are_one_join() {
    let mut nodes = two_makers(panel(), store());
    nodes.extend([
        N::goal("demo.cli"),
        N::task("demo.cli.watch").creates(&["PanelState"]),
    ]);

    assert_eq!(only(&nodes).sides.len(), 3);
}

#[test]
fn an_abandoned_maker_makes_nothing() {
    quiet(&two_makers(panel(), store().status("abandoned")));
}

#[test]
fn two_types_that_each_make_a_method_of_one_name_are_not_a_join() {
    for (one, other) in [("Panel::new", "Store::new"), ("Panel.body", "Store.body")] {
        quiet(&two_makers(
            panel().creates(&[one]),
            store().creates(&[other]),
        ));
    }
}

#[test]
fn a_goal_and_its_own_child_declaring_one_name_are_not_a_join() {
    quiet(&[
        N::goal("demo.ui").creates(&["PanelState"]),
        N::task("demo.ui.panel").creates(&["PanelState"]),
    ]);
}

#[test]
fn a_goals_own_name_counts_when_no_task_beneath_it_declares_it() {
    let join = only(&[
        N::goal("demo.ui")
            .creates(&["PanelState"])
            .touches(&["src/ui.rs"]),
        N::task("demo.ui.panel"),
        N::goal("demo.net"),
        N::task("demo.net.store").creates(&["PanelState"]),
    ]);

    assert_eq!(join.sides, strings(&["demo.net.store", "demo.ui"]));
}

// ---------------------------------------------------------------------------
// Older plans, which list what they make under `changes`
// ---------------------------------------------------------------------------

#[test]
fn in_a_plan_that_never_uses_creates_two_changers_in_different_files_are_a_join() {
    let a = N::task("demo.ui.panel").changes(&["PanelState"]);
    let b = N::task("demo.net.poll.store").changes(&["PanelState"]);
    let mut nodes = two_makers(a, b);
    nodes[2] = N::goal("demo.net").after(&["demo.ui"]);

    assert_eq!(keys(&joins(&nodes)), ["made_twice:rust:PanelState"]);
}

#[test]
fn in_a_plan_that_never_uses_creates_an_ordered_edit_of_one_file_is_not_a_join() {
    let file = ["src/shared.rs"];
    quiet(&[
        N::goal("demo.ui"),
        N::task("demo.ui.first")
            .changes(&["PanelState"])
            .touches(&file),
        N::task("demo.ui.second")
            .changes(&["PanelState"])
            .touches(&file)
            .after(&["demo.ui.first"]),
    ]);
}

#[test]
fn once_any_task_uses_creates_a_change_to_a_name_is_not_making_it() {
    let a = N::task("demo.ui.panel").changes(&["PanelState"]);
    let b = N::task("demo.net.poll.store").changes(&["PanelState"]);
    let mut nodes = two_makers(a, b);
    nodes.push(N::task("demo.ui.other").creates(&["Unrelated"]));

    quiet(&nodes);
}

// ---------------------------------------------------------------------------
// L5-4: one name in two languages
// ---------------------------------------------------------------------------

#[test]
fn one_name_made_in_rust_and_in_swift_is_not_a_join() {
    let b = N::task("demo.net.poll.store")
        .creates(&["PanelState"])
        .touches(&["app/Store.swift"]);

    quiet(&two_makers(panel(), b));
}

#[test]
fn a_name_written_with_two_colons_is_rust_whatever_files_the_task_touches() {
    let a = N::task("demo.ui.panel")
        .creates(&["Panel::open"])
        .touches(&["app/Panel.swift"]);
    let b = N::task("demo.net.poll.store").creates(&["Panel::open"]);

    let join = only(&two_makers(a, b));

    assert!(join.key.starts_with("made_twice:rust:"), "{}", join.key);
}

#[test]
fn a_name_in_an_unknown_language_clashes_with_any_language() {
    let b = N::task("demo.net.poll.store")
        .creates(&["PanelState"])
        .touches(&["scripts/build"]);
    let a = panel().touches(&["app/Panel.swift"]);

    assert_eq!(only(&two_makers(a, b)).sides.len(), 2);
}

// ---------------------------------------------------------------------------
// L5-2: a statement that somebody else will do it
// ---------------------------------------------------------------------------

#[test]
fn two_goals_that_each_name_the_other_for_a_hook_are_one_open_join_saying_so() {
    let mut nodes = vec![
        N::goal("demo.panel").says(&[SUPPLIES]),
        N::task("demo.panel.view"),
        N::goal("demo.shell").says(&["demo.panel connects the hook `onNeedsAccess`"]),
        menu(),
    ];

    let join = only(&nodes);
    assert!(matches!(join.kind, JoinKind::Link));
    assert!(matches!(join.state, JoinState::Open));
    assert_eq!(join.key, "link:any:onNeedsAccess");
    assert!(
        join.line.contains("each side names the other"),
        "{}",
        join.line
    );
    assert_eq!(join.statements.len(), 2);

    // A third statement, in the root plan, is the same join.
    nodes.push(N::goal("demo").says(&["`panel` wires `onNeedsAccess` into the menu"]));
    let join = only(&nodes);
    assert_eq!(join.statements.len(), 3);
}

#[test]
fn a_statement_naming_another_node_is_a_join_whose_line_names_that_node() {
    let join = only(&asked(SUPPLIES, &[menu()]));

    assert!(matches!(join.kind, JoinKind::Link));
    assert!(matches!(join.state, JoinState::Open));
    assert!(join.line.contains("shell"), "{}", join.line);
    assert!(
        !join.line.contains("each side names the other"),
        "{}",
        join.line
    );
    assert_eq!(join.statements.len(), 1);
    assert_eq!(join.statements[0].node_id, "demo.panel");
    assert_eq!(join.statements[0].text, SUPPLIES);
    assert_eq!(join.sides, strings(&["demo.panel"]));
}

#[test]
fn a_tasks_own_statement_counts_and_the_task_is_a_side() {
    let join = only(&[
        N::goal("demo.panel"),
        N::task("demo.panel.view").says(&["`shell` supplies `onNeedsAccess`"]),
        N::goal("demo.shell"),
        menu(),
    ]);

    assert_eq!(join.sides, strings(&["demo.panel.view"]));
}

#[test]
fn every_connecting_verb_in_any_tense_and_voice_makes_a_join() {
    for line in [
        "`shell` supplies `onNeedsAccess`",
        "`shell` will provide `onNeedsAccess`",
        "`shell` connected `onNeedsAccess`",
        "`shell` wires `onNeedsAccess`",
        "`shell` sets `onNeedsAccess`",
        "`shell` fills in `onNeedsAccess`",
        "`shell` hooks up `onNeedsAccess`",
        "The hook `onNeedsAccess` is supplied by demo.shell",
        "This goal waits on the hook `onNeedsAccess`, which goal `shell` supplies",
    ] {
        let found = joins(&asked(line, &[menu()]));
        assert_eq!(keys(&found), ["link:any:onNeedsAccess"], "{line}");
    }
}

#[test]
fn a_code_name_is_one_with_a_dot_colons_parentheses_an_inner_capital_or_a_declaration() {
    for name in ["Panel.banner", "Panel::banner", "banner()", "showBanner"] {
        let line = format!("`shell` supplies `{name}`");
        assert_eq!(joins(&asked(&line, &[menu()])).len(), 1, "{line}");
    }
    let mut nodes = asked("`shell` supplies `banner`", &[menu()]);
    nodes.push(N::task("demo.panel.skin").uses(&["banner"]).body("Skin."));
    assert_eq!(joins(&nodes).len(), 1, "a declared plain name");
}

#[test]
fn a_statement_that_says_a_node_does_not_connect_is_not_a_join() {
    quiet(&asked(
        "demo.shell does not connect the hook `onNeedsAccess`",
        &[menu()],
    ));
}

#[test]
fn a_statement_with_no_code_name_is_not_a_join() {
    quiet(&asked("demo.shell supplies the access hook", &[menu()]));
}

#[test]
fn a_statement_that_names_only_its_own_node_is_not_a_join() {
    quiet(&asked(
        "demo.panel connects the hook `onNeedsAccess`",
        &[menu()],
    ));
}

#[test]
fn a_last_id_part_two_nodes_share_names_neither() {
    let mut nodes = asked("`shell` supplies `onNeedsAccess`", &[menu()]);
    nodes.extend([N::goal("demo.other"), N::goal("demo.other.shell")]);

    quiet(&nodes);
}

// ---------------------------------------------------------------------------
// L5-3: when the link is made, and when it cannot be known
// ---------------------------------------------------------------------------

#[test]
fn a_task_makes_a_link_by_creating_or_changing_the_name_or_committing_to_it_or_being_done_by_it() {
    let places = [
        ("creates", menu().creates(&["onNeedsAccess"])),
        ("changes", menu().changes(&["onNeedsAccess"])),
        ("commits_to", menu().says(&["calls `onNeedsAccess`"])),
        ("done_when", menu().done_when("`onNeedsAccess` fires.")),
    ];
    for (place, task) in places {
        let found = joins(&asked(SUPPLIES, &[task]));
        assert!(found.is_empty(), "made in {place}: {:?}", keys(&found));
    }
}

#[test]
fn a_task_that_only_uses_the_name_or_mentions_it_in_its_body_does_not_make_the_link() {
    let places = [
        ("uses", menu().uses(&["onNeedsAccess"])),
        ("body", menu().body("Call `onNeedsAccess` on launch.")),
    ];
    for (place, task) in places {
        let found = joins(&asked(SUPPLIES, &[task]));
        assert_eq!(keys(&found), ["link:any:onNeedsAccess"], "only in {place}");
        assert!(matches!(found[0].state, JoinState::Open), "{place}");
    }

    let line = "demo.shell connects `showBanner` to `onNeedsAccess`";
    let both = menu().uses(&["showBanner", "onNeedsAccess"]);
    assert_eq!(
        keys(&joins(&asked(line, &[both]))),
        ["link:any:onNeedsAccess,showBanner"]
    );
}

#[test]
fn a_done_when_line_that_hands_the_name_to_someone_else_does_not_make_the_link() {
    let task = menu().done_when("demo.panel supplies `onNeedsAccess`.");

    assert!(matches!(
        only(&asked(SUPPLIES, &[task])).state,
        JoinState::Open
    ));
}

#[test]
fn a_plain_word_that_happens_to_be_the_name_does_not_make_the_link() {
    let line = "demo.shell supplies `Menu.refresh`";

    only(&asked(
        line,
        &[menu().done_when("Pull to refresh still works.")],
    ));
    quiet(&asked(line, &[menu().done_when("A pull calls `refresh`.")]));
}

#[test]
fn two_things_one_node_supplies_may_each_be_made_by_a_task_of_its_own() {
    let line = "demo.shell supplies `onTap` and `onHold`";
    let tap = || menu().creates(&["onTap"]);
    let hold = N::task("demo.shell.dock").creates(&["onHold"]);

    quiet(&asked(line, &[tap(), hold]));
    only(&asked(line, &[tap()]));
}

#[test]
fn a_link_between_two_names_is_made_only_by_one_task_that_makes_both_ends() {
    let line = "demo.shell connects `showBanner` to `onNeedsAccess`";

    quiet(&asked(
        line,
        &[menu().changes(&["showBanner", "onNeedsAccess"])],
    ));
    quiet(&asked(
        line,
        &[menu()
            .creates(&["showBanner"])
            .says(&["Calls `onNeedsAccess`"])],
    ));

    let join = only(&asked(
        line,
        &[
            menu().creates(&["showBanner"]),
            N::task("demo.shell.dock").creates(&["onNeedsAccess"]),
        ],
    ));
    assert_eq!(join.key, "link:any:onNeedsAccess,showBanner");
    assert_eq!(join.names, strings(&["onNeedsAccess", "showBanner"]));
    assert_eq!(
        join.sides,
        strings(&["demo.panel", "demo.shell.dock", "demo.shell.menu"])
    );
}

#[test]
fn a_name_written_with_its_owner_and_without_is_one_name_in_a_link() {
    let named = "demo.shell supplies the hook `Panel.onNeedsAccess`";
    let other = "demo.panel connects `onNeedsAccess()`";
    let mut nodes = asked(named, &[menu()]);
    nodes[2] = N::goal("demo.shell").says(&[other]);
    assert_eq!(only(&nodes).statements.len(), 2);

    quiet(&asked(named, &[menu().creates(&["onNeedsAccess"])]));
}

/// The fault that prompted this: each plan says the other goal does it.
fn each_names_the_other(panel: &[N], shell: &[N]) -> Vec<N> {
    let mut nodes = vec![
        N::goal("demo.panel")
            .says(&["Rows call the hook `Panel.onTap`, which goal `shell` supplies"]),
        N::goal("demo.shell").says(&["goal `panel` connects `onTap` to `showMenu`"]),
    ];
    nodes.extend_from_slice(panel);
    nodes.extend_from_slice(shell);
    nodes
}

#[test]
fn when_each_side_names_the_other_each_statement_must_be_made_by_the_node_it_names() {
    let rows = || N::task("demo.panel.rows").creates(&["Panel.onTap"]);
    let menu = || N::task("demo.shell.menu").creates(&["showMenu"]);
    let wires = || rows().done_when("A tap on a row reaches showMenu through onTap.");
    let supplies = || menu().creates(&["showMenu", "onTap"]);

    let join = only(&each_names_the_other(&[rows()], &[menu()]));
    assert!(matches!(join.state, JoinState::Open));
    assert_eq!(join.key, "link:any:onTap,showMenu");

    // The panel's statement names the shell, so the panel's own task cannot
    // meet it.
    let join = only(&each_names_the_other(&[wires()], &[menu()]));
    assert!(
        join.line.contains("no task of demo.shell connects"),
        "{}",
        join.line
    );
    let join = only(&each_names_the_other(&[rows()], &[supplies()]));
    assert!(
        join.line.contains("no task of demo.panel connects"),
        "{}",
        join.line
    );

    quiet(&each_names_the_other(&[wires()], &[supplies()]));
}

#[test]
fn a_task_that_only_repeats_that_someone_else_supplies_it_does_not_make_the_link() {
    // The menu meets what is asked of the shell; only the panel's part is left.
    let menu = || N::task("demo.shell.menu").creates(&["showMenu", "onTap"]);
    let rows = |line: &str| N::task("demo.panel.rows").says(&[line]);

    let repeats = rows("`shell` connects `onTap` to `showMenu`");
    let join = only(&each_names_the_other(&[repeats], &[menu()]));
    assert!(matches!(join.state, JoinState::Open));
    assert!(
        join.line.contains("no task of demo.panel connects"),
        "{}",
        join.line
    );

    let own = rows("Connects `onTap` to `showMenu`");
    quiet(&each_names_the_other(&[own], &[menu()]));
}

#[test]
fn a_node_named_without_backticks_takes_the_link_off_the_task_that_repeats_it() {
    let menu = || N::task("demo.shell.menu").creates(&["showMenu", "onTap"]);
    let rows = N::task("demo.panel.rows").says(&["goal shell connects `onTap` to `showMenu`"]);

    let join = only(&each_names_the_other(&[rows], &[menu()]));

    assert!(matches!(join.state, JoinState::Open));
    assert!(
        join.line.contains("no task of demo.panel connects"),
        "{}",
        join.line
    );
}

#[test]
fn a_task_may_make_a_link_about_a_name_that_is_also_the_last_part_of_its_id() {
    let mut nodes = asked(
        "demo.shell connects `status` to `onTap`",
        &[N::task("demo.shell.status").says(&["Connects `status` to `onTap`"])],
    );
    nodes.push(N::task("demo.panel.rows").uses(&["status"]));

    quiet(&nodes);
}

#[test]
fn a_link_is_not_known_yet_while_one_of_the_named_goals_has_no_tasks() {
    let join = only(&each_names_the_other(&[], &[menu()]));
    assert!(matches!(join.state, JoinState::NotKnownYet));
}

#[test]
fn a_plain_word_in_a_sentence_does_not_put_a_task_on_a_link() {
    let mut nodes = asked("`shell` supplies `banner`", &[menu().body("Nothing.")]);
    nodes.push(N::task("demo.panel.skin").uses(&["banner"]));
    nodes.push(N::task("demo.panel.copy").body("Write the text of the banner."));

    assert_eq!(
        only(&nodes).sides,
        strings(&["demo.panel", "demo.panel.skin"])
    );
}

#[test]
fn a_link_to_a_goal_with_no_tasks_yet_is_not_known_yet() {
    let join = only(&asked(SUPPLIES, &[]));

    assert!(matches!(join.state, JoinState::NotKnownYet));
    assert!(!join.state.is_open());
}

// ---------------------------------------------------------------------------
// Each statement is met by the node it names
// ---------------------------------------------------------------------------

const CONNECTS: &str = "demo.panel connects the hook `onNeedsAccess`";

/// Each goal says the other one does its part of one hook.
fn mutual(view: N, menu: N) -> Vec<N> {
    vec![
        N::goal("demo.panel").says(&[SUPPLIES]),
        view,
        N::goal("demo.shell").says(&[CONNECTS]),
        menu,
    ]
}

fn view() -> N {
    N::task("demo.panel.view")
}

#[test]
fn a_task_that_only_uses_the_hook_does_not_close_two_goals_that_name_each_other() {
    let join = only(&mutual(view().uses(&["onNeedsAccess"]), menu()));

    assert!(matches!(join.state, JoinState::Open));
    assert!(
        join.line.contains("each side names the other"),
        "{}",
        join.line
    );
    assert_eq!(join.statements.len(), 2);
}

#[test]
fn a_task_of_one_named_goal_meets_only_the_statements_that_name_that_goal() {
    let connects = || view().says(&["Connects `onNeedsAccess`"]);

    let join = only(&mutual(connects(), menu()));
    assert!(matches!(join.state, JoinState::Open));
    assert!(
        join.line.contains("no task of demo.shell connects"),
        "{}",
        join.line
    );
    assert!(
        !join.line.contains("each side names the other"),
        "{}",
        join.line
    );

    let supplies = menu().creates(&["onNeedsAccess"]);
    let join = only(&mutual(view(), supplies.clone()));
    assert!(
        join.line.contains("no task of demo.panel connects"),
        "{}",
        join.line
    );

    quiet(&mutual(connects(), supplies));
}

#[test]
fn only_statement_writers_and_tasks_that_declare_or_commit_to_the_name_are_sides_of_a_link() {
    let mut nodes = asked(SUPPLIES, &[menu()]);
    nodes.extend([
        N::task("demo.panel.skin").uses(&["onNeedsAccess"]),
        N::task("demo.panel.log").says(&["Logs `onNeedsAccess`"]),
        N::task("demo.panel.copy").body("Leave `onNeedsAccess` alone."),
        N::task("demo.panel.notes").done_when("`onNeedsAccess` is unchanged."),
    ]);

    assert_eq!(
        only(&nodes).sides,
        strings(&["demo.panel", "demo.panel.log", "demo.panel.skin"])
    );
}

// ---------------------------------------------------------------------------
// A line that hands a name to another node does not make it
// ---------------------------------------------------------------------------

/// Which of `lines`, written by the menu where the panel and the shell each say
/// the other connects the hook, are wrongly taken to make the hook for the
/// shell. Each is tried in `commits_to` and in `done_when`.
fn taken_as_made<S: AsRef<str>>(lines: &[S], others: &[N]) -> Vec<String> {
    let mut wrong = Vec::new();
    for line in lines.iter().map(AsRef::as_ref) {
        for (place, task) in [
            ("commits_to", menu().says(&[line])),
            ("done_when", menu().done_when(line)),
        ] {
            let mut nodes = mutual(view(), task);
            nodes.extend_from_slice(others);
            let shell_still_owes = joins(&nodes)
                .iter()
                .any(|j| j.state.is_open() && j.line.contains("demo.shell"));
            if !shell_still_owes {
                wrong.push(format!("{place}: {line}"));
            }
        }
    }
    wrong
}

#[track_caller]
fn assert_hands_off<S: AsRef<str>>(lines: &[S], others: &[N]) {
    let wrong = taken_as_made(lines, others);
    assert!(
        wrong.is_empty(),
        "taken to make the hook:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn a_line_that_says_another_node_does_the_connecting_makes_no_name_however_the_node_is_written() {
    assert_hands_off(
        &[
            "goal panel connects `onNeedsAccess`",
            "Relies on demo.panel supplying `onNeedsAccess`",
            "Relies on panel supplying `onNeedsAccess`",
            "Relies on `panel` supplying `onNeedsAccess`",
            "Relies on `demo.panel` supplying `onNeedsAccess`",
            "the panel goal will connect `onNeedsAccess`",
            "Waits for panel to connect `onNeedsAccess`",
            "Waits for `demo.panel` to connect `onNeedsAccess`",
            "Calls `onNeedsAccess`, which the panel supplies",
            "`onNeedsAccess` is supplied by the panel",
            "`onNeedsAccess` is wired up by goal panel",
            "Panel connects `onNeedsAccess`",
            "The panel, once built, connects `onNeedsAccess`",
            "goal panel draws the rows and connects `onNeedsAccess`",
            "`onNeedsAccess` stays as it is; goal panel connects it",
            "Calls the panel-supplied `onNeedsAccess`",
            "Uses the sibling goal (demo.panel) supplying `onNeedsAccess`",
        ],
        &[],
    );
}

#[test]
fn every_connecting_verb_in_any_form_hands_the_name_to_the_node_doing_it() {
    let verbs = [
        ["supply", "supplies", "supplying", "supplied"],
        ["provide", "provides", "providing", "provided"],
        ["connect", "connects", "connecting", "connected"],
        ["wire", "wires", "wiring", "wired"],
        ["set", "sets", "setting", "set"],
        ["fill in", "fills in", "filling in", "filled in"],
        ["hook up", "hooks up", "hooking up", "hooked up"],
    ];
    let lines: Vec<String> = verbs
        .iter()
        .flat_map(|[bare, third, ing, past]| {
            [
                format!("goal panel will {bare} `onNeedsAccess`"),
                format!("goal panel {third} `onNeedsAccess`"),
                format!("goal panel is {ing} `onNeedsAccess`"),
                format!("goal panel {past} `onNeedsAccess`"),
            ]
        })
        .collect();

    assert_hands_off(&lines, &[]);
}

#[test]
fn a_sibling_task_doing_the_connecting_is_another_node_too() {
    assert_hands_off(
        &[
            "task dock connects `onNeedsAccess`",
            "`onNeedsAccess` is supplied by demo.shell.dock",
        ],
        &[N::task("demo.shell.dock")],
    );
}

#[test]
fn a_last_id_part_two_nodes_share_still_hands_the_name_off() {
    assert_hands_off(
        &["goal panel connects `onNeedsAccess`"],
        &[N::goal("demo.other"), N::goal("demo.other.panel")],
    );
}

#[test]
fn a_line_in_which_the_task_or_a_goal_above_it_does_the_connecting_makes_the_name() {
    let mut wrong = Vec::new();
    for line in [
        "Connects `onNeedsAccess` to the panel",
        "Supplies demo.panel with `onNeedsAccess`",
        "After demo.panel lands, connects `onNeedsAccess`",
        "Opens the panel and connects `onNeedsAccess`",
        "The menu connects `onNeedsAccess`",
        "goal shell supplies `onNeedsAccess`",
        "Calls `onNeedsAccess`",
        "Calls `onNeedsAccess` when the panel opens",
    ] {
        for (place, task) in [
            ("commits_to", menu().says(&[line])),
            ("done_when", menu().done_when(line)),
        ] {
            if !joins(&asked(SUPPLIES, &[task])).is_empty() {
                wrong.push(format!("{place}: {line}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "not taken to make the hook:\n{}",
        wrong.join("\n")
    );
}

// ---------------------------------------------------------------------------
// When a word is a node, and a line a statement
// ---------------------------------------------------------------------------

#[test]
fn a_node_called_by_one_plain_word_is_named_in_a_plan_only_in_backticks() {
    for line in [
        "shell supplies `onNeedsAccess`",
        "goal shell supplies `onNeedsAccess`",
    ] {
        quiet(&asked(line, &[menu()]));
    }
    for line in ["goal `shell` supplies `onNeedsAccess`", SUPPLIES] {
        only(&asked(line, &[menu()]));
    }
}

#[test]
fn a_sentence_that_only_happens_to_hold_a_node_word_and_a_verb_word_is_no_join() {
    for line in [
        "The api sets a header and reads `User.name`",
        "The `api` sets a header and reads `User.name`",
        "Adds a server setting `maxRetries`",
        "Adds a `server` setting `maxRetries`",
        "Uses the wire format from `codec.rs`",
        "Uses the `codec` wire format from `codec.rs`",
        "The `codec` wire format `Codec.encode`",
        "The api supplies one small list of all the rows `onTap`",
        "The `api` supplies one small list of all the rows `onTap`",
    ] {
        let mut nodes = asked(line, &[menu()]);
        nodes.extend([
            N::goal("demo.api"),
            N::goal("demo.server"),
            N::goal("demo.codec"),
        ]);
        let found = joins(&nodes);
        assert!(found.is_empty(), "{line}: {:?}", keys(&found));
    }
}

// ---------------------------------------------------------------------------
// Busy files
// ---------------------------------------------------------------------------

#[test]
fn a_busy_files_order_breaks_ties_by_work_under_way_then_by_priority_then_by_id() {
    let id = |n: usize| format!("demo.g{n}.t");
    let mut nodes = Vec::new();
    for n in 1..=6 {
        nodes.push(N::goal(&format!("demo.g{n}")));
        nodes.push(N::task(&id(n)).touches(&["src/hub.rs"]));
    }
    // A node file may not give a task a priority, so it is given here.
    let mut snap = scanned(&nodes);
    for (n, priority) in [(3, Priority::Low), (5, Priority::High), (6, Priority::High)] {
        let file = snap.files.iter_mut().find(|f| f.node.node_id == id(n));
        file.unwrap().node.priority = Some(priority);
    }

    let found = busy_files(&Tree::build(&snap), |task| {
        if task == id(4) {
            Work::Started
        } else {
            Work::Waiting
        }
    });

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].tasks, [4, 5, 6, 3, 1, 2].map(id));
}

// ---------------------------------------------------------------------------
// Determinism and speed
// ---------------------------------------------------------------------------

#[test]
fn a_join_key_does_not_depend_on_which_node_or_word_comes_first() {
    let forwards = asked(
        "`shell` connects `showBanner` to `Panel.onNeedsAccess()`",
        &[menu()],
    );
    let backwards = asked(
        "`shell` connects `onNeedsAccess` to `showBanner`",
        &[menu()],
    );
    assert_eq!(only(&forwards).key, "link:any:onNeedsAccess,showBanner");
    assert_eq!(only(&backwards).key, "link:any:onNeedsAccess,showBanner");

    let swapped = two_makers(
        N::task("demo.ui.panel").creates(&["Zed", "PanelState"]),
        N::task("demo.net.poll.store").creates(&["PanelState", "Zed"]),
    );
    assert_eq!(
        keys(&joins(&swapped)),
        ["made_twice:rust:PanelState", "made_twice:rust:Zed"]
    );
}

#[test]
fn a_plan_of_300_tasks_has_its_joins_found_in_under_a_second() {
    let mut nodes = Vec::new();
    for g in 0..30 {
        let goal = format!("demo.g{g}");
        let next = format!("demo.g{}", (g + 1) % 30);
        let line = format!("{next} supplies the hook `onEvent{g}`");
        nodes.push(N::goal(&goal).says(&[line.as_str()]));
        for t in 0..10 {
            let own = format!("Widget{g}x{t}");
            let shared = format!("Shared{t}");
            let used = format!("onEvent{}", (g + t) % 30);
            nodes.push(
                N::task(&format!("{goal}.t{t}"))
                    .creates(&[own.as_str(), shared.as_str()])
                    .uses(&[used.as_str()])
                    .body("Do the probe work, then report it.\n".repeat(20).as_str()),
            );
        }
    }
    let tree = tree(&nodes);

    let found = find(&tree);
    // The best of three: a busy machine can slow any one run.
    let took = (0..3)
        .map(|_| {
            let started = Instant::now();
            find(&tree);
            started.elapsed()
        })
        .min()
        .unwrap();

    let distinct: BTreeSet<&str> = found.iter().map(|j| j.key.as_str()).collect();
    assert_eq!(distinct.len(), found.len(), "each key once");
    assert!(distinct.contains("made_twice:rust:Shared0"));
    assert!(took < Duration::from_secs(1), "took {took:?}");
}
