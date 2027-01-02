//! `lambert.joins`, `lambert.join_settle` and what an open join does to the
//! board, stated as tests through `ops::call` over a temp lambert root, a temp
//! state dir, a fixed clock and a scripted `FakeSources`.
//!
//! Status write-back is edge-triggered, so every snapshot of file bytes is
//! taken after one read call.

mod common;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use common::{added_name, checked, job, pr_facts, pr_names, pr_url, FakeSources, JobFactsExt};
use lambert_core::built::CheckState;
use lambert_core::clock::FixedClock;
use lambert_core::config::{JobPlanSettings, LambertSettings};
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::links::link_all;
use lambert_core::ops::{call, OpContext, ToolError};
use lambert_core::pr_names::{NameKind, PrName};
use lambert_core::scan::Repository;
use lambert_core::sources::{DocPrint, JobFacts, JobState, LinkSources, PrFacts, PrStatus};
use lambert_core::status::compute;
use lambert_core::tree::Tree;
use lambert_core::validate::{parse, split, Split};
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Node files
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct N {
    id: String,
    goal: bool,
    status: &'static str,
    summary: &'static str,
    committed_at: &'static str,
    updated: &'static str,
    after: Vec<String>,
    commits: Vec<String>,
    touches: Vec<String>,
    creates: Vec<String>,
    changes: Vec<String>,
    uses: Vec<String>,
    jobs: Vec<String>,
    /// Further front matter lines, each ending in a newline.
    extra: String,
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
            summary: "Do the probe work.",
            committed_at: "2026-12-05",
            updated: "2026-12-05",
            after: Vec::new(),
            commits: Vec::new(),
            touches: Vec::new(),
            creates: Vec::new(),
            changes: Vec::new(),
            uses: Vec::new(),
            jobs: Vec::new(),
            extra: String::new(),
        }
    }

    fn task(id: &str) -> N {
        N {
            goal: false,
            touches: vec![format!("src/{id}.rs")],
            ..N::goal(id)
        }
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

    fn jobs(mut self, ids: &[&str]) -> N {
        self.jobs = strings(ids);
        self
    }

    /// Link pull request `owner/repo#number` by hand.
    fn pr(mut self, number: u32) -> N {
        self.extra
            .push_str(&format!("prs: [\"owner/repo#{number}\"]\n"));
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
        if !self.goal
            || !self.commits.is_empty()
            || !self.creates.is_empty()
            || !self.changes.is_empty()
            || !self.touches.is_empty()
        {
            t.push_str(&format!(
                "approach:\n  summary: {}\n  commits_to: {}\n  touches: {}\n  interfaces:\n    \
                 creates: {}\n    changes: {}\n    uses: {}\n  constraints_read: []\n  \
                 committed_at: {}\n",
                self.summary,
                json!(self.commits),
                json!(self.touches),
                json!(self.creates),
                json!(self.changes),
                json!(self.uses),
                self.committed_at,
            ));
        }
        if !self.goal {
            t.push_str("done_when: The probe answers.\n");
        }
        if !self.jobs.is_empty() {
            t.push_str(&format!("mother_jobs: {}\n", json!(self.jobs)));
        }
        t.push_str(&self.extra);
        t.push_str(&format!(
            "created: 2026-12-03\nupdated: {}\n---\n# Probe {}\n",
            self.updated, self.id
        ));
        t
    }
}

fn node_rel(id: &str) -> String {
    match id.split_once('.') {
        Some((root, _)) => format!(".claude/lambert/nodes/{root}/{id}.md"),
        None => format!("docs/prds/{id}.md"),
    }
}

// ---------------------------------------------------------------------------
// Plans
// ---------------------------------------------------------------------------

const PANEL: &str = "demo.ui.panel";
const THEME: &str = "demo.ui.theme";
const STORE: &str = "demo.net.poll.store";
const TWICE: &str = "made_twice:rust:PanelState";
const LINK: &str = "link:any:onNeedsAccess";

fn panel() -> N {
    N::task(PANEL).creates(&["PanelState"])
}

fn store() -> N {
    N::task(STORE).creates(&["PanelState"])
}

/// `PanelState` is made by two tasks in different goals at different depths,
/// too far apart for a conflict between siblings. `theme` has nothing to do
/// with it.
fn twice() -> Vec<N> {
    vec![
        N::goal("demo"),
        N::goal("demo.ui"),
        panel(),
        N::task(THEME),
        N::goal("demo.net"),
        N::goal("demo.net.poll"),
        store(),
    ]
}

/// The asking side of [`linked`]. It creates something, so the plan is one
/// that says what it creates, and its open joins hold.
fn view() -> N {
    N::task("demo.panel.view").creates(&["PanelView"])
}

/// `demo.panel` says `demo.shell` supplies a hook; no task there does.
fn linked() -> Vec<N> {
    vec![
        N::goal("demo"),
        N::goal("demo.panel").says(&["demo.shell supplies the hook `onNeedsAccess`"]),
        view().uses(&["onNeedsAccess"]),
        N::goal("demo.shell"),
        N::task("demo.shell.menu"),
    ]
}

/// `count` tasks, each alone in its own goal under `demo.hub`, all touching
/// `file`.
fn crowded(count: usize, file: &str) -> Vec<N> {
    let mut nodes = vec![N::goal("demo"), N::goal("demo.hub")];
    for i in 1..=count {
        nodes.push(N::goal(&format!("demo.hub.g{i}")));
        nodes.push(N::task(&format!("demo.hub.g{i}.t")).touches(&[file]));
    }
    nodes
}

const HUB: &str = "src/hub.rs";
const BUSY: &str = "busy_file:src/hub.rs";

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
}

struct Rig {
    base: TempDir,
    state: TempDir,
    engine: Engine,
    sources: FakeSources,
}

impl Rig {
    fn new(nodes: Vec<N>) -> Rig {
        Rig::with(nodes, FakeSources::new())
    }

    /// The plan, with the host's facts, after one read call.
    fn with(nodes: Vec<N>, sources: FakeSources) -> Rig {
        let rig = Rig::unread(nodes, sources);
        rig.ok("lambert.list", json!({}));
        rig
    }

    fn unread(nodes: Vec<N>, sources: FakeSources) -> Rig {
        let base = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = base.path().join("root");
        fs::create_dir_all(root.join("docs/prds")).unwrap();
        let engine = Engine::open(EngineConfig {
            root,
            state_dir: state.path().to_path_buf(),
            clock: Arc::new(FixedClock(now())),
            settings: LambertSettings {
                job_plan: JobPlanSettings {
                    repo: "owner/repo".to_string(),
                    base_branch: "main".to_string(),
                    suggested_config: "suggested_config:\n  model: probe-model".to_string(),
                    ..JobPlanSettings::default()
                },
                ..LambertSettings::default()
            },
        })
        .expect("the engine opens");
        let rig = Rig {
            base,
            state,
            engine,
            sources,
        };
        for n in &nodes {
            rig.write(n);
        }
        rig
    }

    fn abs(&self, rel: &str) -> PathBuf {
        self.base.path().join("root").join(rel)
    }

    fn put(&self, rel: &str, text: &str) {
        let path = self.abs(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn write(&self, n: &N) {
        self.put(&node_rel(&n.id), &n.text());
    }

    fn file(&self, id: &str) -> String {
        fs::read_to_string(self.abs(&node_rel(id))).unwrap()
    }

    /// A node's parsed front matter, as JSON.
    fn front(&self, id: &str) -> Value {
        let bytes = self.file(id).into_bytes();
        let Split::Block {
            fm_start, fm_end, ..
        } = split(&bytes)
        else {
            panic!("{id} has no front matter");
        };
        let yaml = std::str::from_utf8(&bytes[fm_start..fm_end]).unwrap();
        let node = parse(yaml).unwrap_or_else(|p| panic!("{id}: {p:?}"));
        serde_json::to_value(node).unwrap()
    }

    fn call(&self, name: &str, args: Value) -> Result<Value, ToolError> {
        call(
            &self.engine,
            &self.sources,
            name,
            &args,
            OpContext {
                by: "tester",
                now: now(),
            },
        )
    }

    fn ok(&self, name: &str, args: Value) -> Value {
        self.call(name, args)
            .unwrap_or_else(|e| panic!("{name} failed: {}", e.to_json()))
    }

    fn report(&self, goal: &str) -> Value {
        self.ok("lambert.joins", json!({ "node_id": goal }))
    }

    fn full_report(&self, goal: &str) -> Value {
        self.ok(
            "lambert.joins",
            json!({ "node_id": goal, "include_answered": true }),
        )
    }

    fn settle(&self, args: Value) -> Value {
        self.ok("lambert.join_settle", args)
    }

    fn get(&self, id: &str) -> Value {
        self.ok("lambert.get", json!({ "node_id": id }))
    }

    /// Every file under the root, and the history log.
    fn snapshot(&self) -> (BTreeMap<PathBuf, Vec<u8>>, Option<Vec<u8>>) {
        let mut files = BTreeMap::new();
        walk(self.base.path(), &mut files);
        (
            files,
            fs::read(self.state.path().join("history.jsonl")).ok(),
        )
    }

    /// `name` with `args` fails with `code` and writes nothing at all.
    fn refused(&self, name: &str, args: Value, code: &str) -> ToolError {
        let before = self.snapshot();
        let err = match self.call(name, args.clone()) {
            Ok(v) => panic!("{name} {args} should have failed, answered {v}"),
            Err(e) => e,
        };
        assert_eq!(err.code, code, "{args}: {}", err.to_json());
        assert_eq!(self.snapshot(), before, "{args}: a refusal writes nothing");
        err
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

// ---------------------------------------------------------------------------
// Reading answers
// ---------------------------------------------------------------------------

fn list<'a>(report: &'a Value, key: &str) -> &'a Vec<Value> {
    report[key]
        .as_array()
        .unwrap_or_else(|| panic!("no `{key}` list in {report}"))
}

fn join<'a>(report: &'a Value, key: &str) -> &'a Value {
    list(report, "joins")
        .iter()
        .find(|j| j["key"] == key)
        .unwrap_or_else(|| panic!("no join {key} in {report}"))
}

fn busy<'a>(report: &'a Value, key: &str) -> &'a Value {
    list(report, "busy_files")
        .iter()
        .find(|j| j["key"] == key)
        .unwrap_or_else(|| panic!("no busy file {key} in {report}"))
}

/// The keys in `open_joins`; none when the field is absent.
fn held_by_joins(answer: &Value) -> Vec<String> {
    answer["open_joins"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|j| j["key"].as_str().unwrap().to_string())
        .collect()
}

#[track_caller]
fn assert_held(rig: &Rig, id: &str, key: &str) {
    let node = rig.get(id);
    assert_eq!(node["status"], "blocked", "{id}: {node}");
    assert_eq!(held_by_joins(&node), [key], "{id}");
}

#[track_caller]
fn assert_ready(rig: &Rig, id: &str) {
    let node = rig.get(id);
    assert_eq!(node["status"], "ready", "{id}: {node}");
    assert!(node.get("open_joins").is_none(), "{id}: {node}");
}

/// The join `key` of `demo` is answered and listed only when asked for.
#[track_caller]
fn assert_answered(rig: &Rig, key: &str, answer: &str) {
    let open = rig.report("demo");
    assert!(
        list(&open, "joins").iter().all(|j| j["key"] != key),
        "{open}"
    );
    assert_eq!(open["counts"]["open"], 0, "{open}");
    assert_eq!(open["counts"]["answered"], 1, "{open}");
    let all = rig.full_report("demo");
    let found = join(&all, key);
    assert_eq!(found["state"], "answered", "{found}");
    assert_eq!(found["answer"]["answer"], answer, "{found}");
    assert!(found.get("settle").is_none(), "{found}");
    assert_eq!(all["counts"], open["counts"]);
}

fn settle_args(answer: &str, extra: Value) -> Value {
    let mut args = json!({ "node_id": "demo", "join": TWICE, "answer": answer });
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    args
}

fn separate() -> Value {
    settle_args("separate", json!({ "reason": "Two different states." }))
}

// ---------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------

#[test]
fn an_open_join_is_listed_with_its_sides_its_state_and_how_to_settle_it() {
    let rig = Rig::new(twice());

    let report = rig.report("demo");

    let found = join(&report, TWICE);
    assert_eq!(list(&report, "joins").len(), 1, "{report}");
    assert_eq!(found["kind"], "made_twice");
    assert_eq!(found["language"], "rust");
    assert_eq!(found["shared"], json!(["PanelState"]));
    assert_eq!(found["sides"], json!([STORE, PANEL]));
    assert_eq!(found["state"], "open");
    assert_eq!(found["finished"], false);
    for key in ["provides", "connects", "uses", "statements"] {
        assert!(found[key].is_array(), "{key}: {found}");
    }
    assert!(found.get("proof").is_some(), "{found}");
    assert!(found.get("contract").is_none(), "{found}");
    assert!(found.get("answer").is_none(), "{found}");
    assert!(found["line"].is_string());
    assert_eq!(found["settle"]["tool"], "lambert.join_settle");
    assert_eq!(report["busy_files"], json!([]));
    assert_eq!(report["counts"]["open"], 1);
    assert_eq!(report["counts"]["answered"], 0);
    assert_eq!(report["counts"]["not_known_yet"], 0);
    assert_eq!(report["counts"]["extra_tasks"]["used"], 0);
}

#[test]
fn the_offered_settle_call_of_a_join_can_be_made_as_it_is() {
    for (nodes, key) in [(twice(), TWICE), (linked(), LINK)] {
        let rig = Rig::new(nodes);
        let offered = join(&rig.report("demo"), key)["settle"].clone();

        rig.ok(offered["tool"].as_str().unwrap(), offered["args"].clone());

        assert_eq!(join(&rig.full_report("demo"), key)["state"], "answered");
    }
}

#[test]
fn listing_joins_changes_no_file() {
    let rig = Rig::new(twice());
    let before = rig.snapshot();

    rig.report("demo");
    rig.full_report("demo");

    assert_eq!(rig.snapshot(), before);
}

#[test]
fn joins_of_a_task_is_not_a_goal_and_of_an_unknown_id_is_not_found() {
    let rig = Rig::new(twice());

    rig.refused("lambert.joins", json!({ "node_id": PANEL }), "not_a_goal");
    rig.refused(
        "lambert.joins",
        json!({ "node_id": "demo.nope" }),
        "not_found",
    );
    rig.refused(
        "lambert.join_settle",
        json!({ "node_id": PANEL, "join": TWICE, "answer": "separate", "reason": "R." }),
        "not_a_goal",
    );
    rig.refused(
        "lambert.join_settle",
        json!({ "node_id": "demo.nope", "join": TWICE, "answer": "separate", "reason": "R." }),
        "not_found",
    );
}

// ---------------------------------------------------------------------------
// L5-5: what an open join holds
// ---------------------------------------------------------------------------

#[test]
fn only_the_unstarted_tasks_on_an_open_join_stop_being_ready() {
    let rig = Rig::new(twice());
    let line = join(&rig.report("demo"), TWICE)["line"].clone();

    for id in [PANEL, STORE] {
        assert_held(&rig, id, TWICE);
        let node = rig.get(id);
        assert_eq!(node["open_joins"], json!([{ "key": TWICE, "line": line }]));
        assert_eq!(node["blocked_on"], json!([]), "nothing is added: {node}");
        assert!(ids(&node["attention"]).contains(&"open_join".to_string()));
    }
    assert_ready(&rig, THEME);
    for goal in ["demo.ui", "demo.net", "demo"] {
        let attention = ids(&rig.get(goal)["attention"]);
        assert!(attention.contains(&"open_join".to_string()), "{goal}");
    }
}

#[test]
fn a_running_task_on_an_open_join_is_not_changed() {
    let mut nodes = twice();
    nodes[2] = panel().jobs(&["job-1"]);
    let rig = Rig::with(
        nodes,
        FakeSources::new().with_job(job("job-1").state(JobState::Running)),
    );

    let running = rig.get(PANEL);
    assert_eq!(running["status"], "in-progress", "{running}");
    assert!(running.get("open_joins").is_none(), "{running}");
    assert_held(&rig, STORE, TWICE);
}

#[test]
fn a_link_with_no_task_among_its_sides_is_put_on_the_named_goal() {
    let mut nodes = linked();
    nodes[2] = view();
    let rig = Rig::new(nodes);

    assert_eq!(held_by_joins(&rig.get("demo.shell")), [LINK]);
    assert_eq!(rig.get("demo.shell")["attention"], json!(["open_join"]));
    assert_ready(&rig, "demo.shell.menu");
}

#[test]
fn a_link_named_to_a_task_that_does_not_mention_it_is_put_on_the_goal_above_the_task() {
    let mut nodes = linked();
    nodes[1] = N::goal("demo.panel").says(&["demo.shell.menu supplies `onNeedsAccess`"]);
    nodes[2] = view();
    let rig = Rig::new(nodes);

    assert_eq!(held_by_joins(&rig.get("demo.shell")), [LINK]);
    let menu = rig.get("demo.shell.menu");
    assert!(menu.get("open_joins").is_none(), "{menu}");
    assert_ready(&rig, "demo.shell.menu");
}

#[test]
fn a_plan_whose_root_has_two_files_has_each_join_once() {
    let rig = Rig::new(twice());
    rig.put(".claude/prds/demo.md", &N::goal("demo").text());

    let report = rig.report("demo.ui");

    assert_eq!(list(&report, "joins").len(), 1, "{report}");
    assert_held(&rig, PANEL, TWICE);
}

#[test]
fn a_link_that_is_not_known_yet_holds_nothing_and_is_counted_apart() {
    let mut nodes = linked();
    nodes.pop();
    let rig = Rig::new(nodes);

    let report = rig.report("demo");
    assert_eq!(join(&report, LINK)["state"], "not_known_yet");
    assert_eq!(report["counts"]["not_known_yet"], 1);
    assert_eq!(report["counts"]["open"], 0);
    assert_ready(&rig, "demo.panel.view");
}

#[test]
fn a_job_plan_is_refused_for_a_held_task_and_says_which_join_holds_it() {
    let rig = Rig::new(twice());
    let line = join(&rig.report("demo"), TWICE)["line"]
        .as_str()
        .unwrap()
        .to_string();

    let err = rig.refused("lambert.job_plan", json!({ "node_id": PANEL }), "not_ready");

    let reason = err.extra["reason"].as_str().unwrap();
    assert!(reason.contains(&line), "{reason}");
}

// ---------------------------------------------------------------------------
// A hold is shown, never written
// ---------------------------------------------------------------------------

/// [`twice`] before its makers collide: `store` makes something else.
fn not_yet_twice() -> Vec<N> {
    let mut nodes = twice();
    nodes[6] = N::task(STORE).creates(&["StoreState"]);
    nodes
}

/// No file under the root, and no history line, differs from `before`.
#[track_caller]
fn assert_unwritten(rig: &Rig, before: &(BTreeMap<PathBuf, Vec<u8>>, Option<Vec<u8>>)) {
    let (files, history) = rig.snapshot();
    let written: Vec<&PathBuf> = files
        .iter()
        .filter(|(path, bytes)| before.0.get(*path) != Some(*bytes))
        .map(|(path, _)| path)
        .collect();
    assert!(written.is_empty(), "written: {written:?}");
    assert_eq!(files.len(), before.0.len(), "a file was removed");
    let text = |h: &Option<Vec<u8>>| {
        h.as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    };
    assert_eq!(text(&history), text(&before.1), "history");
}

#[track_caller]
fn assert_no_attention(rig: &Rig, id: &str, reason: &str) {
    let attention = ids(&rig.get(id)["attention"]);
    assert!(
        !attention.contains(&reason.to_string()),
        "{id}: {attention:?}"
    );
}

// Also L5-11: none of these files has a field that joins added.
#[test]
fn a_join_that_comes_to_hold_tasks_is_shown_but_writes_nothing_into_any_node_file() {
    let rig = Rig::new(not_yet_twice());
    assert_ready(&rig, PANEL);
    assert_ready(&rig, STORE);

    rig.write(&store());
    let before = rig.snapshot();

    for _ in 0..2 {
        rig.ok("lambert.list", json!({}));
        assert_unwritten(&rig, &before);
        rig.report("demo");
        rig.full_report("demo");
        for id in [PANEL, STORE] {
            assert_held(&rig, id, TWICE);
            assert!(ids(&rig.get(id)["attention"]).contains(&"open_join".to_string()));
        }
        for id in [PANEL, STORE, "demo.ui", "demo.net", "demo.net.poll", "demo"] {
            assert_no_attention(&rig, id, "status_drift");
        }
        rig.refused("lambert.job_plan", json!({ "node_id": PANEL }), "not_ready");
        assert_unwritten(&rig, &before);
    }

    // Nothing was written to hold them, so nothing is left to undo.
    rig.settle(separate());
    for id in [PANEL, STORE] {
        assert_ready(&rig, id);
        assert_eq!(rig.front(id)["status"], "ready", "{id}");
        assert_no_attention(&rig, id, "status_drift");
    }
}

#[test]
fn a_done_written_by_hand_into_a_task_that_a_join_holds_stays_on_disk() {
    let rig = Rig::new(not_yet_twice());
    let panel_done = N {
        status: "done",
        ..panel()
    };
    let store_done = N {
        status: "done",
        ..store()
    };

    // Written in the same moment as the join appears.
    rig.write(&store());
    rig.write(&panel_done);
    for _ in 0..2 {
        rig.ok("lambert.list", json!({}));
        rig.report("demo");
        assert_eq!(rig.file(PANEL), panel_done.text());
    }

    // Written once the join has been holding the task for a while.
    rig.write(&store_done);
    for _ in 0..2 {
        rig.ok("lambert.list", json!({}));
        rig.report("demo");
        assert_eq!(rig.file(STORE), store_done.text());
    }
}

#[test]
fn a_task_created_onto_an_open_join_is_stored_ready_and_shown_blocked() {
    let mut nodes = twice();
    nodes.pop();
    let rig = Rig::new(nodes);

    rig.ok(
        "lambert.node_create",
        json!({
            "parent_id": "demo.net.poll", "node_id": STORE, "title": "Store", "grain": "task",
            "approach": {
                "summary": "Keep the state.", "commits_to": ["one store"],
                "touches": ["src/store.rs"], "interfaces": { "creates": ["PanelState"] },
            },
            "done_when": "The store answers.",
        }),
    );

    assert_eq!(rig.front(STORE)["status"], "ready");
    assert_held(&rig, STORE, TWICE);
    assert_held(&rig, PANEL, TWICE);
    for id in [PANEL, STORE] {
        assert_eq!(rig.front(id)["status"], "ready", "{id}");
    }
}

#[test]
fn in_a_plan_that_never_says_what_it_creates_joins_are_listed_but_hold_nothing() {
    let mut nodes = twice();
    nodes[2] = N::task(PANEL).changes(&["PanelState"]);
    nodes[6] = N::task(STORE).changes(&["PanelState"]);
    let rig = Rig::new(nodes);

    let report = rig.report("demo");
    assert_eq!(join(&report, TWICE)["state"], "open", "{report}");
    for id in [PANEL, STORE] {
        assert_ready(&rig, id);
        rig.ok("lambert.job_plan", json!({ "node_id": id }));
    }

    let mut nodes = linked();
    nodes[2] = N::task("demo.panel.view").uses(&["onNeedsAccess"]);
    let rig = Rig::new(nodes);

    let report = rig.report("demo");
    assert_eq!(join(&report, LINK)["state"], "open", "{report}");
    assert_ready(&rig, "demo.panel.view");
}

#[test]
fn a_join_whose_tasks_are_all_done_holds_nothing_and_says_it_is_finished() {
    let mut nodes = twice();
    nodes[2] = panel().jobs(&["job-1"]);
    nodes[6] = store().jobs(&["job-2"]);
    let rig = Rig::with(
        nodes,
        FakeSources::new()
            .with_job(job("job-1").state(JobState::Succeeded))
            .with_job(job("job-2").state(JobState::Succeeded)),
    );

    let report = rig.full_report("demo");

    assert_eq!(join(&report, TWICE)["finished"], true, "{report}");
    for id in [PANEL, STORE] {
        let node = rig.get(id);
        assert_eq!(node["status"], "done", "{node}");
        assert!(node.get("open_joins").is_none(), "{node}");
    }
    for id in [PANEL, STORE, "demo.ui", "demo.net", "demo"] {
        assert_no_attention(&rig, id, "open_join");
    }
}

#[test]
fn a_link_whose_named_node_has_finished_is_listed_as_finished_and_raises_nothing() {
    // With and without the asking task declaring the name.
    for asking in [view(), view().uses(&["onNeedsAccess"])] {
        let mut nodes = linked();
        nodes[2] = asking;
        nodes[4] = N::task("demo.shell.menu").jobs(&["job-1"]);
        let rig = Rig::with(
            nodes,
            FakeSources::new().with_job(job("job-1").state(JobState::Succeeded)),
        );

        let report = rig.full_report("demo");

        assert_eq!(join(&report, LINK)["finished"], true, "{report}");
        assert_ready(&rig, "demo.panel.view");
        for id in ["demo.shell", "demo.panel", "demo"] {
            let node = rig.get(id);
            assert!(node.get("open_joins").is_none(), "{node}");
            assert_no_attention(&rig, id, "open_join");
        }
    }
}

// ---------------------------------------------------------------------------
// An unmade link does not go silent
// ---------------------------------------------------------------------------

/// The link is open and unfinished, counted, and raised on the named goal and
/// on the root.
#[track_caller]
fn assert_raised_on_the_shell(rig: &Rig) {
    let report = rig.report("demo");
    let found = join(&report, LINK);
    assert_eq!(found["state"], "open", "{found}");
    assert_eq!(found["finished"], false, "{found}");
    assert_eq!(report["counts"]["open"], 1, "{report}");
    let shell = rig.get("demo.shell");
    assert_eq!(held_by_joins(&shell), [LINK], "{shell}");
    for id in ["demo.shell", "demo"] {
        let attention = ids(&rig.get(id)["attention"]);
        assert!(
            attention.contains(&"open_join".to_string()),
            "{id}: {attention:?}"
        );
    }
}

/// The asking task gets a job while the named goal has no tasks, and only then
/// does the named goal get a task, which says nothing of the hook.
#[track_caller]
fn assert_raised_when_the_named_goal_is_planned_late(asking: N, job_state: JobState, status: &str) {
    let mut nodes = linked();
    nodes[2] = asking.clone();
    nodes.pop();
    let rig = Rig::with(
        nodes,
        FakeSources::new().with_job(job("job-1").state(job_state)),
    );
    let report = rig.report("demo");
    assert_eq!(join(&report, LINK)["state"], "not_known_yet", "{report}");

    rig.write(&asking.jobs(&["job-1"]));
    rig.ok("lambert.list", json!({}));
    assert_eq!(rig.get("demo.panel.view")["status"], status);

    rig.write(&N::task("demo.shell.menu"));
    let before = rig.snapshot();

    assert_raised_on_the_shell(&rig);
    assert_ready(&rig, "demo.shell.menu");
    let view = rig.get("demo.panel.view");
    assert_eq!(view["status"], status, "{view}");
    assert!(view.get("open_joins").is_none(), "{view}");
    assert_unwritten(&rig, &before);
}

#[test]
fn a_link_left_unmade_by_a_goal_planned_after_the_asker_was_done_is_raised_on_that_goal() {
    assert_raised_when_the_named_goal_is_planned_late(view(), JobState::Succeeded, "done");
}

#[test]
fn a_done_asker_that_uses_the_hook_does_not_finish_a_link_the_named_goal_has_not_made() {
    assert_raised_when_the_named_goal_is_planned_late(
        view().uses(&["onNeedsAccess"]),
        JobState::Succeeded,
        "done",
    );
}

#[test]
fn a_link_left_unmade_while_the_asker_is_running_is_raised_on_the_named_goal() {
    assert_raised_when_the_named_goal_is_planned_late(view(), JobState::Running, "in-progress");
}

#[test]
fn a_running_asker_that_uses_the_hook_does_not_carry_the_link_so_the_named_goal_shows_it() {
    assert_raised_when_the_named_goal_is_planned_late(
        view().uses(&["onNeedsAccess"]),
        JobState::Running,
        "in-progress",
    );
}

#[test]
fn a_link_an_unstarted_task_is_held_by_is_not_shown_on_the_named_goal_as_well() {
    let rig = Rig::new(linked());

    assert_held(&rig, "demo.panel.view", LINK);
    let shell = rig.get("demo.shell");
    assert!(shell.get("open_joins").is_none(), "{shell}");
}

#[test]
fn in_an_older_plan_a_link_that_holds_no_task_is_raised_on_the_named_goal() {
    let mut nodes = linked();
    nodes[2] = N::task("demo.panel.view").uses(&["onNeedsAccess"]);
    let rig = Rig::new(nodes);

    assert_ready(&rig, "demo.panel.view");
    assert_ready(&rig, "demo.shell.menu");
    assert_raised_on_the_shell(&rig);
}

#[test]
fn a_join_of_two_makers_that_are_both_done_is_not_counted_as_open() {
    let mut nodes = twice();
    nodes[2] = panel().jobs(&["job-1"]);
    nodes[6] = store().jobs(&["job-2"]);
    let rig = Rig::with(
        nodes,
        FakeSources::new()
            .with_job(job("job-1").state(JobState::Succeeded))
            .with_job(job("job-2").state(JobState::Succeeded)),
    );

    let report = rig.full_report("demo");

    assert_eq!(join(&report, TWICE)["finished"], true, "{report}");
    assert_eq!(report["counts"]["open"], 0, "{report}");
}

#[test]
fn a_link_whose_named_node_is_done_is_not_counted_as_open() {
    let mut nodes = linked();
    nodes[4] = N::task("demo.shell.menu").jobs(&["job-1"]);
    let rig = Rig::with(
        nodes,
        FakeSources::new().with_job(job("job-1").state(JobState::Succeeded)),
    );

    let report = rig.full_report("demo");

    assert_eq!(join(&report, LINK)["finished"], true, "{report}");
    assert_eq!(report["counts"]["open"], 0, "{report}");
}

#[test]
fn an_answered_link_is_finished_when_its_owner_is_done_and_not_when_the_asker_is() {
    for (done, finished) in [("demo.panel.view", false), ("demo.shell.menu", true)] {
        let state = |id: &str| {
            if id == done {
                JobState::Succeeded
            } else {
                JobState::Running
            }
        };
        let mut nodes = linked();
        nodes[2] = view().uses(&["onNeedsAccess"]).jobs(&["job-1"]);
        nodes[4] = N::task("demo.shell.menu").jobs(&["job-2"]);
        let rig = Rig::with(
            nodes,
            FakeSources::new()
                .with_job(job("job-1").state(state("demo.panel.view")))
                .with_job(job("job-2").state(state("demo.shell.menu"))),
        );

        let all = rig.settle(json!({
            "node_id": "demo", "join": LINK, "answer": "owner", "owner": "demo.shell.menu",
        }));

        assert_eq!(join(&all, LINK)["state"], "answered", "{all}");
        assert_eq!(join(&all, LINK)["finished"], finished, "{done} is done");
    }
}

// ---------------------------------------------------------------------------
// L5-6: answering
// ---------------------------------------------------------------------------

#[test]
fn naming_an_owner_closes_the_join_and_the_held_tasks_become_ready() {
    let rig = Rig::new(twice());

    let answer = rig.settle(settle_args("owner", json!({ "owner": PANEL })));

    assert_eq!(answer["changed"], json!(["demo"]));
    assert_eq!(join(&answer, TWICE)["state"], "answered");
    assert_ready(&rig, PANEL);
    assert_ready(&rig, STORE);
    assert_answered(&rig, TWICE, "owner");
}

#[test]
fn an_answer_is_stored_on_the_lowest_goal_that_holds_every_side() {
    let rig = Rig::new(twice());

    rig.settle(separate());

    let stored = rig.front("demo")["joins"][0].clone();
    assert_eq!(stored["key"], TWICE);
    assert_eq!(stored["answer"], "separate");
    assert_eq!(stored["by"], "tester");
    assert_eq!(stored["reason"], "Two different states.");
    assert_eq!(stored["names"], json!(["PanelState"]));
    let sides: Vec<&str> = stored["sides"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            assert!(!s["hash"].as_str().unwrap().is_empty(), "{s}");
            s["node_id"].as_str().unwrap()
        })
        .collect();
    assert_eq!(sides, [STORE, PANEL]);
}

#[test]
fn saying_the_two_are_separate_closes_the_join() {
    let rig = Rig::new(twice());

    rig.settle(separate());

    assert_ready(&rig, PANEL);
    assert_ready(&rig, STORE);
    assert_answered(&rig, TWICE, "separate");
}

#[test]
fn naming_who_goes_first_orders_the_other_side_after_it() {
    let rig = Rig::new(twice());

    let answer = rig.settle(settle_args("first", json!({ "first": PANEL })));

    let changed = answer["changed"].as_array().unwrap();
    assert!(changed.contains(&json!(STORE)), "{answer}");
    assert_eq!(rig.front(STORE)["after"], json!([PANEL]));
    assert_ready(&rig, PANEL);
    let waiting = rig.get(STORE);
    assert_eq!(waiting["blocked_on"], json!([PANEL]), "{waiting}");
    assert!(waiting.get("open_joins").is_none(), "{waiting}");
    assert_answered(&rig, TWICE, "first");
}

#[test]
fn going_first_adds_no_order_to_a_side_that_has_already_started() {
    let mut nodes = twice();
    nodes[6] = store().jobs(&["job-1"]);
    let rig = Rig::with(
        nodes,
        FakeSources::new().with_job(job("job-1").state(JobState::Running)),
    );

    rig.settle(settle_args("first", json!({ "first": PANEL })));

    assert_eq!(rig.front(STORE)["after"], json!([]));
    assert_ready(&rig, PANEL);
}

#[test]
fn an_owner_closes_a_link_join_and_frees_the_task_it_held() {
    let rig = Rig::new(linked());
    assert_held(&rig, "demo.panel.view", LINK);

    rig.settle(json!({
        "node_id": "demo", "join": LINK, "answer": "owner", "owner": "demo.shell.menu",
    }));

    assert_ready(&rig, "demo.panel.view");
    assert_answered(&rig, LINK, "owner");
}

#[test]
fn an_answer_that_cannot_be_taken_is_refused_and_changes_no_file() {
    let mut nodes = twice();
    nodes.push(N::goal("other"));
    let rig = Rig::new(nodes);
    rig.put(
        ".claude/lambert/nodes/other/other.task.md",
        &N::task("other.task").text(),
    );
    rig.report("demo");

    let bad = [
        settle_args("owner", json!({ "owner": "demo.ui" })),
        settle_args("owner", json!({ "owner": "demo.nope" })),
        settle_args("owner", json!({ "owner": "other.task" })),
        settle_args("owner", json!({})),
        settle_args("first", json!({})),
        settle_args("separate", json!({})),
        settle_args("shrug", json!({ "reason": "R." })),
        settle_args("order", json!({})),
        settle_args(
            "same_thing",
            json!({ "names": ["PanelState"], "tasks": [PANEL, STORE] }),
        ),
        settle_args(
            "owner",
            json!({ "owner": PANEL, "contract": "../outside.json" }),
        ),
        settle_args(
            "owner",
            json!({ "owner": PANEL, "contract": "/etc/outside.json" }),
        ),
    ];
    for args in bad {
        rig.refused("lambert.join_settle", args, "invalid_args");
    }
    rig.refused(
        "lambert.join_settle",
        json!({ "node_id": "demo", "join": "made_twice:rust:Nope", "answer": "separate",
                "reason": "R." }),
        "no_such_join",
    );
    rig.refused(
        "lambert.join_settle",
        json!({ "node_id": "demo", "answer": "separate", "reason": "R." }),
        "invalid_args",
    );
}

#[test]
fn going_first_when_that_would_make_a_loop_is_refused_and_changes_no_file() {
    let mut nodes = twice();
    nodes[6] = store().after(&[PANEL]);
    let rig = Rig::new(nodes);

    rig.refused(
        "lambert.join_settle",
        settle_args("first", json!({ "first": STORE })),
        "cycle",
    );
}

#[test]
fn an_owner_that_is_superseded_or_abandoned_is_refused() {
    let superseded = N {
        extra: format!("superseded_by: {PANEL}\n"),
        ..N::task(THEME)
    };
    let abandoned = N {
        status: "abandoned",
        ..N::task(THEME)
    };
    for gone in [abandoned, superseded] {
        let mut nodes = twice();
        nodes[3] = gone;
        let rig = Rig::new(nodes);

        rig.refused(
            "lambert.join_settle",
            settle_args("owner", json!({ "owner": THEME })),
            "invalid_args",
        );
    }
}

#[test]
fn going_first_may_already_wait_for_a_side_that_is_finished() {
    let mut nodes = twice();
    nodes[2] = panel().after(&[STORE]);
    nodes[6] = store().jobs(&["job-1"]);
    let rig = Rig::with(
        nodes,
        FakeSources::new().with_job(job("job-1").state(JobState::Succeeded)),
    );

    rig.settle(settle_args("first", json!({ "first": PANEL })));

    assert_eq!(rig.front(STORE)["after"], json!([]));
    assert_ready(&rig, PANEL);
    assert_answered(&rig, TWICE, "first");
}

#[test]
fn a_contract_or_proof_that_is_not_text_is_refused_and_changes_no_file() {
    let rig = Rig::new(twice());
    rig.report("demo");

    for key in ["contract", "proof"] {
        for value in [json!(5), json!(["docs/a.json"]), json!({ "path": "a" })] {
            rig.refused(
                "lambert.join_settle",
                settle_args("owner", json!({ "owner": PANEL, (key): value })),
                "invalid_args",
            );
        }
    }
}

// ---------------------------------------------------------------------------
// L5-4: the same thing in two languages
// ---------------------------------------------------------------------------

const SAME: &str = "same_thing:rust+swift:PanelMsg";

/// `PanelMsg` is made in Rust and in Swift.
fn two_languages() -> Vec<N> {
    vec![
        N::goal("demo"),
        N::goal("demo.core"),
        N::task("demo.core.msg").creates(&["PanelMsg"]),
        N::goal("demo.app"),
        N::task("demo.app.msg")
            .creates(&["PanelMsg"])
            .touches(&["app/PanelMsg.swift"]),
    ]
}

#[test]
fn a_same_thing_answer_is_not_replaced_by_one_about_other_names_or_tasks() {
    let mut nodes = two_languages();
    nodes.push(N::task("demo.core.log"));
    nodes.push(N::task("demo.app.log").touches(&["app/Log.swift"]));
    let rig = Rig::new(nodes);
    let about = |names: &str, tasks: [&str; 2]| json!({ "node_id": "demo", "answer": "same_thing", "names": [names], "tasks": tasks });
    let first = about("PanelMsg", ["demo.core.msg", "demo.app.msg"]);
    let others = ["demo.core.log", "demo.app.log"];
    rig.settle(first);

    let mut other_names = about("Unrelated", others);
    other_names["join"] = json!(SAME);
    rig.refused("lambert.join_settle", other_names, "invalid_args");
    rig.refused(
        "lambert.join_settle",
        about("PanelMsg", others),
        "invalid_args",
    );
    rig.refused(
        "lambert.join_settle",
        json!({ "node_id": "demo", "join": SAME, "answer": "separate", "reason": "R." }),
        "invalid_args",
    );

    // Naming the join says that replacing its answer is meant.
    let mut again = about("PanelMsg", others);
    again["join"] = json!(SAME);
    let report = rig.settle(again);
    assert_eq!(
        join(&report, SAME)["sides"],
        json!(["demo.app.log", "demo.core.log"])
    );
}

#[test]
fn a_same_thing_join_opens_again_when_a_side_changes_and_its_offered_call_closes_it() {
    let rig = Rig::new(two_languages());
    rig.settle(json!({
        "node_id": "demo", "answer": "same_thing", "names": ["PanelMsg"],
        "tasks": ["demo.core.msg", "demo.app.msg"],
    }));

    rig.write(&N {
        summary: "Do the probe work another way.",
        ..N::task("demo.core.msg").creates(&["PanelMsg"])
    });

    let found = join(&rig.report("demo"), SAME).clone();
    assert_eq!(found["state"], "reopened", "{found}");
    assert_held(&rig, "demo.core.msg", SAME);
    rig.settle(found["settle"]["args"].clone());
    assert_ready(&rig, "demo.core.msg");
}

#[test]
fn saying_two_names_are_the_same_thing_lists_a_join_with_its_contract() {
    let rig = Rig::new(two_languages());
    assert_eq!(rig.full_report("demo")["joins"], json!([]));
    rig.put("docs/panel-msg.json", "{}\n");

    let answer = rig.settle(json!({
        "node_id": "demo", "answer": "same_thing", "names": ["PanelMsg"],
        "tasks": ["demo.core.msg", "demo.app.msg"], "contract": "docs/panel-msg.json",
    }));

    let found = join(&answer, "same_thing:rust+swift:PanelMsg");
    assert_eq!(found["kind"], "same_thing");
    assert_eq!(found["state"], "answered");
    assert_eq!(found["contract"], "docs/panel-msg.json");
    assert_eq!(found["sides"], json!(["demo.app.msg", "demo.core.msg"]));
    assert_eq!(
        join(&rig.full_report("demo"), "same_thing:rust+swift:PanelMsg"),
        found
    );
    assert_ready(&rig, "demo.core.msg");
    assert_ready(&rig, "demo.app.msg");
}

const MESSAGES: &str = "same_thing:rust+swift:PanelMessage,PanelMsg";

/// Two names, each made by one task; `app` touches `app_file`.
fn two_names(app_file: &str) -> Vec<N> {
    let mut nodes = two_languages();
    nodes[4] = N::task("demo.app.msg")
        .creates(&["PanelMessage"])
        .touches(&[app_file]);
    nodes
}

fn same_messages() -> Value {
    json!({
        "node_id": "demo", "answer": "same_thing", "names": ["PanelMsg", "PanelMessage"],
        "tasks": ["demo.core.msg", "demo.app.msg"],
    })
}

#[test]
fn tasks_that_are_all_in_one_known_language_are_not_one_thing_in_two() {
    let rig = Rig::new(two_names("src/message.rs"));

    rig.refused("lambert.join_settle", same_messages(), "invalid_args");
}

#[test]
fn a_task_of_unknown_language_may_be_the_other_side_of_a_same_thing_answer() {
    let rig = Rig::new(two_names("scripts/build"));

    rig.settle(same_messages());
}

#[test]
fn a_same_thing_join_is_no_longer_listed_once_its_sides_are_all_in_one_language() {
    let rig = Rig::new(two_names("app/Message.swift"));
    rig.settle(same_messages());
    join(&rig.full_report("demo"), MESSAGES);

    rig.write(
        &N::task("demo.app.msg")
            .creates(&["PanelMessage"])
            .touches(&["src/message.rs"]),
    );

    assert_eq!(rig.full_report("demo")["joins"], json!([]));
    assert_ready(&rig, "demo.core.msg");
    assert_ready(&rig, "demo.app.msg");
}

// ---------------------------------------------------------------------------
// L5-7: when an answer stops holding
// ---------------------------------------------------------------------------

#[track_caller]
fn assert_reopened(rig: &Rig) {
    let report = rig.report("demo");
    let found = join(&report, TWICE);
    assert_eq!(found["state"], "reopened", "{found}");
    assert_eq!(found["was"]["answer"], "separate", "{found}");
    assert!(found.get("answer").is_none(), "{found}");
    assert!(found["settle"].is_object(), "{found}");
    assert_eq!(report["counts"]["open"], 1);
    assert_eq!(report["counts"]["answered"], 0);
    assert_held(rig, PANEL, TWICE);
}

#[test]
fn an_answered_join_opens_again_when_a_sides_approach_changes_the_same_day() {
    let rig = Rig::new(twice());
    rig.settle(separate());

    rig.write(&N {
        summary: "Do the probe work another way.",
        ..store()
    });

    assert_reopened(&rig);
}

#[test]
fn an_answered_join_opens_again_when_a_new_maker_of_the_name_appears() {
    let rig = Rig::new(twice());
    rig.settle(separate());

    rig.write(&N::goal("demo.cli"));
    rig.write(&N::task("demo.cli.watch").creates(&["PanelState"]));

    assert_reopened(&rig);
}

/// Plan `demo.panel` again so that it commits to `line`.
fn replan_panel(rig: &Rig, line: &str) {
    // The answer is stored on `demo.panel`, so the edit must keep its file.
    rig.ok(
        "lambert.node_update",
        json!({
            "node_id": "demo.panel",
            "reason": "The wording moved.",
            "approach": {
                "summary": "Show the panel.",
                "constraints_read": [],
                "commits_to": [line],
            },
        }),
    );
}

#[test]
fn an_answered_link_opens_again_when_a_statement_about_it_changes_and_shows_the_old_answer() {
    let rig = Rig::new(linked());
    let owner = json!({
        "node_id": "demo", "join": LINK, "answer": "owner", "owner": "demo.shell.menu",
        "proof": "The menu test taps a row.",
    });
    rig.settle(owner);
    assert_eq!(
        join(&rig.full_report("demo"), LINK)["proof"],
        "The menu test taps a row."
    );

    replan_panel(&rig, "demo.shell will wire the hook `onNeedsAccess`");

    let report = rig.report("demo");
    let found = join(&report, LINK);
    assert_eq!(found["state"], "reopened", "{found}");
    assert_eq!(found["was"]["owner"], "demo.shell.menu", "{found}");
}

#[test]
fn an_answer_to_a_link_is_neither_shown_nor_taken_for_a_link_with_other_names() {
    let mut nodes = linked();
    nodes.extend([N::goal("demo.other"), N::task("demo.other.fix")]);
    let rig = Rig::new(nodes);
    rig.settle(json!({
        "node_id": "demo", "join": LINK, "answer": "owner", "owner": "demo.other.fix",
    }));

    replan_panel(&rig, "demo.shell connects `onNeedsAccess` to `showBanner`");

    let wider = "link:any:onNeedsAccess,showBanner";
    let assert_plain_open = || {
        let report = rig.report("demo");
        let found = join(&report, wider);
        assert_eq!(found["state"], "open", "{found}");
        assert!(found.get("was").is_none(), "{found}");
        assert!(found.get("answer").is_none(), "{found}");
    };
    assert_plain_open();
    // The owner of the other answer does not work for this link.
    rig.write(&N::task("demo.other.fix").creates(&["onNeedsAccess", "showBanner"]));
    assert_plain_open();
}

#[test]
fn the_owner_of_a_link_answer_counts_for_every_statement() {
    let shell = |line: &str| N::goal("demo.shell").says(&[line]);
    let mut nodes = linked();
    nodes[2] = view();
    nodes[3] = shell("demo.panel connects the hook `onNeedsAccess`");
    nodes.extend([N::goal("demo.other"), N::task("demo.other.fix")]);
    let rig = Rig::new(nodes);
    rig.settle(json!({
        "node_id": "demo", "join": LINK, "answer": "owner", "owner": "demo.other.fix",
    }));

    rig.write(&N::task("demo.other.fix").creates(&["onNeedsAccess"]));
    rig.write(&shell("demo.panel will wire the hook `onNeedsAccess`"));

    assert_eq!(join(&rig.full_report("demo"), LINK)["state"], "answered");
}

#[test]
fn a_join_stays_answered_when_its_owner_plans_the_work_it_was_given() {
    let rig = Rig::new(linked());
    rig.settle(json!({
        "node_id": "demo", "join": LINK, "answer": "owner", "owner": "demo.shell.menu",
    }));

    rig.write(&N::task("demo.shell.menu").uses(&["onNeedsAccess"]));

    assert_eq!(join(&rig.full_report("demo"), LINK)["state"], "answered");
    assert_ready(&rig, "demo.shell.menu");
}

#[test]
fn answering_again_replaces_the_stored_answer() {
    let rig = Rig::new(twice());
    rig.settle(separate());
    rig.settle(settle_args("owner", json!({ "owner": PANEL })));

    let stored = rig.front("demo")["joins"].clone();
    assert_eq!(stored.as_array().unwrap().len(), 1, "{stored}");
    assert_eq!(stored[0]["answer"], "owner");
}

#[test]
fn an_answered_join_stays_answered_when_only_a_sides_status_or_dates_change() {
    let rig = Rig::new(twice());
    rig.settle(separate());

    rig.write(&N {
        status: "in-progress",
        updated: "2026-12-22",
        committed_at: "2026-12-22",
        ..store()
    });

    assert_eq!(join(&rig.full_report("demo"), TWICE)["state"], "answered");
    assert_ready(&rig, PANEL);
}

#[test]
fn the_owners_and_the_other_sides_job_plans_show_the_answer() {
    let rig = Rig::new(twice());
    rig.settle(settle_args(
        "owner",
        json!({ "owner": PANEL, "reason": "The panel holds the only copy." }),
    ));

    for id in [PANEL, STORE] {
        let written = rig.ok("lambert.job_plan", json!({ "node_id": id }));
        let text = fs::read_to_string(rig.abs(written["path"].as_str().unwrap())).unwrap();
        let decisions = text
            .split_once("## Decisions that bind this task")
            .and_then(|(_, rest)| rest.split_once("\n## Files to change"))
            .map(|(section, _)| section)
            .expect("a decisions section");
        assert!(
            decisions.contains("The panel holds the only copy."),
            "{id}: {decisions}"
        );
        assert!(decisions.contains("PanelState"), "{id}: {decisions}");
    }
}

// ---------------------------------------------------------------------------
// L5-8: joins that lambert.conflicts also reports
// ---------------------------------------------------------------------------

/// Two sibling tasks that make one name in different files.
fn siblings() -> Vec<N> {
    vec![
        N::goal("demo"),
        N::task("demo.a").creates(&["PanelState"]),
        N::task("demo.b").creates(&["PanelState"]),
    ]
}

#[test]
fn a_join_that_is_also_a_conflict_is_listed_once_and_resolving_the_conflict_answers_it() {
    let rig = Rig::new(siblings());
    let report = rig.report("demo");
    assert_eq!(list(&report, "joins").len(), 1, "{report}");
    assert_eq!(join(&report, TWICE)["settle"]["tool"], "lambert.resolve");
    for id in ["demo.a", "demo.b"] {
        let node = rig.get(id);
        assert!(node.get("open_joins").is_none(), "{node}");
    }
    rig.refused("lambert.join_settle", separate(), "use_resolve");

    rig.ok(
        "lambert.resolve",
        json!({ "node_id": "demo", "between": ["demo.a", "demo.b"], "kind": "reorder",
                "first": "demo.a" }),
    );

    assert_eq!(join(&rig.full_report("demo"), TWICE)["state"], "answered");
    assert_eq!(rig.report("demo")["counts"]["open"], 0);
}

/// The two makers one level below two sibling goals.
fn cousins() -> Vec<N> {
    vec![
        N::goal("demo"),
        N::goal("demo.ui"),
        panel(),
        N::goal("demo.net"),
        N::task("demo.net.store").creates(&["PanelState"]),
    ]
}

#[test]
fn makers_one_level_below_conflicting_goals_are_held_and_sent_to_resolve() {
    let rig = Rig::new(cousins());

    assert_eq!(
        join(&rig.report("demo"), TWICE)["settle"]["tool"],
        "lambert.resolve"
    );
    assert_held(&rig, PANEL, TWICE);
    assert_held(&rig, "demo.net.store", TWICE);
    rig.refused("lambert.join_settle", separate(), "use_resolve");
}

#[test]
fn a_task_that_a_conflict_with_a_goal_already_holds_is_not_held_by_the_join_too() {
    let rig = Rig::new(vec![
        N::goal("demo"),
        N::goal("demo.ui"),
        panel(),
        N::task("demo.store").creates(&["PanelState"]),
    ]);

    let store = rig.get("demo.store");
    assert_eq!(store["blocked_on"], json!(["demo.ui"]), "{store}");
    assert!(store.get("open_joins").is_none(), "{store}");
    assert_held(&rig, PANEL, TWICE);
}

#[test]
fn a_conflict_about_another_name_does_not_answer_the_join() {
    let rig = Rig::new(vec![
        N::goal("demo"),
        N::task("demo.a").creates(&["render()", "Bar"]),
        N::task("demo.b").creates(&["render"]).uses(&["Bar"]),
    ]);

    let report = rig.report("demo");
    let found = join(&report, "made_twice:rust:render");
    assert_eq!(found["settle"]["tool"], "lambert.join_settle", "{found}");
}

#[test]
fn an_old_answer_is_not_shown_once_an_order_on_a_shared_file_settles_the_join() {
    let mut nodes = cousins();
    nodes[3] = N::goal("demo.net").after(&["demo.ui"]);
    let rig = Rig::new(nodes);
    rig.settle(separate());

    rig.write(
        &N::task("demo.net.store")
            .creates(&["PanelState"])
            .touches(&["src/demo.ui.panel.rs"]),
    );

    let report = rig.full_report("demo");
    let found = join(&report, TWICE);
    assert_eq!(found["state"], "answered", "{found}");
    assert!(found.get("answer").is_none(), "{found}");
}

#[test]
fn in_a_plan_that_lists_only_changes_an_order_answer_stays_listed() {
    let rig = Rig::new(twice());
    for id in [PANEL, STORE] {
        let text = N::task(id).touches(&["src/state.rs"]).text();
        let text = text.replace("changes: []", "changes: [PanelState]");
        rig.put(&node_rel(id), &text);
    }

    let answer = rig.settle(settle_args("first", json!({ "first": PANEL })));

    assert_eq!(join(&answer, TWICE)["state"], "answered", "{answer}");
    assert_eq!(answer["counts"]["answered"], 1);
}

#[test]
fn resolving_the_conflict_between_two_goals_answers_the_join_of_their_tasks() {
    let rig = Rig::new(cousins());
    let offered = join(&rig.report("demo"), TWICE)["settle"].clone();

    rig.ok("lambert.resolve", offered["args"].clone());

    assert_eq!(join(&rig.full_report("demo"), TWICE)["state"], "answered");
    assert_eq!(rig.report("demo")["counts"]["open"], 0);
}

#[test]
fn ordering_the_goals_above_does_not_answer_two_makers_in_different_files() {
    let mut nodes = cousins();
    nodes[3] = N::goal("demo.net").after(&["demo.ui"]);
    let rig = Rig::new(nodes);

    let report = rig.report("demo");
    assert_eq!(join(&report, TWICE)["state"], "open");
    assert_eq!(
        join(&report, TWICE)["settle"]["tool"],
        "lambert.join_settle"
    );
    assert_held(&rig, PANEL, TWICE);

    rig.settle(separate());

    assert_ready(&rig, PANEL);
}

// ---------------------------------------------------------------------------
// L5-9: busy files
// ---------------------------------------------------------------------------

fn ids(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("not a list: {v}"))
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn five_unfinished_tasks_on_one_file_get_one_proposed_order_that_holds_no_task() {
    let mut nodes = crowded(5, HUB);
    // g1's task already waits for g4's.
    nodes[3] = N::task("demo.hub.g1.t")
        .touches(&[HUB])
        .after(&["demo.hub.g4.t"]);
    let rig = Rig::new(nodes);
    let before = rig.snapshot();

    let report = rig.report("demo");

    assert_eq!(list(&report, "busy_files").len(), 1, "{report}");
    let found = busy(&report, BUSY);
    assert_eq!(found["file"], HUB);
    assert_eq!(found["goal"], "demo.hub");
    assert_eq!(found["state"], "open");
    assert_eq!(
        found["line"],
        "5 tasks touch src/hub.rs; proposed order ready"
    );
    assert_eq!(found["settle"]["tool"], "lambert.join_settle");
    let order = ids(&found["tasks"]);
    assert_eq!(order.len(), 5);
    let at = |id: &str| order.iter().position(|o| o == id).unwrap();
    assert!(at("demo.hub.g4.t") < at("demo.hub.g1.t"), "{order:?}");
    assert!(!list(found, "steps").is_empty());
    assert_eq!(rig.snapshot(), before, "a proposal writes nothing");
    for i in 2..=5 {
        assert_ready(&rig, &format!("demo.hub.g{i}.t"));
    }
    let goal = rig.get("demo.hub");
    assert_eq!(
        goal["open_joins"],
        json!([{ "key": BUSY, "line": found["line"] }])
    );
    assert!(
        goal["attention"]
            .as_array()
            .unwrap()
            .contains(&json!("open_join")),
        "{goal}"
    );
}

#[test]
fn four_tasks_or_a_test_file_or_a_finished_fifth_task_propose_nothing() {
    for nodes in [crowded(4, HUB), crowded(5, "tests/hub.rs")] {
        let rig = Rig::new(nodes);
        assert_eq!(rig.full_report("demo")["busy_files"], json!([]));
    }
    let mut nodes = crowded(5, HUB);
    nodes[3] = N::task("demo.hub.g1.t").touches(&[HUB]).jobs(&["job-1"]);
    let rig = Rig::with(
        nodes,
        FakeSources::new().with_job(job("job-1").state(JobState::Succeeded)),
    );
    assert_eq!(rig.full_report("demo")["busy_files"], json!([]));
}

#[test]
fn accepting_the_proposed_order_writes_each_step_without_making_a_loop() {
    let rig = Rig::new(crowded(5, HUB));
    let proposal = busy(&rig.report("demo"), BUSY).clone();

    rig.settle(json!({ "node_id": "demo", "join": BUSY, "answer": "order" }));

    for step in list(&proposal, "steps") {
        let id = step["node_id"].as_str().unwrap();
        let written = ids(&rig.front(id)["after"]);
        let wanted = match &step["after"] {
            Value::String(one) => vec![one.clone()],
            many => ids(many),
        };
        for other in wanted {
            assert!(written.contains(&other), "{id} after {other}: {written:?}");
        }
    }
    // With no loop, exactly the first of the chain is ready.
    let ready: Vec<String> = ids(&proposal["tasks"])
        .into_iter()
        .filter(|id| rig.get(id)["status"] == "ready")
        .collect();
    assert_eq!(ready, ids(&proposal["tasks"])[..1]);
    assert_eq!(rig.report("demo")["busy_files"], json!([]));
    assert_eq!(busy(&rig.full_report("demo"), BUSY)["state"], "answered");
    assert!(rig.get("demo.hub").get("open_joins").is_none());
}

#[test]
fn working_side_by_side_closes_a_busy_file_and_orders_nothing() {
    let rig = Rig::new(crowded(5, HUB));

    rig.refused(
        "lambert.join_settle",
        json!({ "node_id": "demo", "join": BUSY, "answer": "side_by_side" }),
        "invalid_args",
    );
    rig.settle(json!({
        "node_id": "demo", "join": BUSY, "answer": "side_by_side",
        "reason": "Each adds its own function.",
    }));

    assert_eq!(busy(&rig.full_report("demo"), BUSY)["state"], "answered");
    assert_eq!(rig.report("demo")["busy_files"], json!([]));
    for i in 1..=5 {
        let id = format!("demo.hub.g{i}.t");
        assert_eq!(rig.front(&id)["after"], json!([]));
    }
}

#[test]
fn a_new_task_on_an_answered_busy_file_proposes_an_order_again() {
    let rig = Rig::new(crowded(5, HUB));
    rig.settle(json!({
        "node_id": "demo", "join": BUSY, "answer": "side_by_side", "reason": "Small edits.",
    }));

    rig.write(&N::task("demo.hub.g1.extra").touches(&[HUB]));

    let found = busy(&rig.report("demo"), BUSY).clone();
    assert_eq!(found["state"], "reopened", "{found}");
    assert_eq!(found["was"]["answer"], "side_by_side");
    assert_eq!(held_by_joins(&rig.get("demo.hub")), [BUSY]);
}

// Node files allow a priority on roots only, so among the tasks of a stored
// plan only the id decides; tests/joins.rs has the tie-break by priority.
#[test]
fn the_proposed_order_keeps_what_must_come_first_and_otherwise_goes_by_id() {
    let mut nodes = crowded(5, HUB);
    // g1's task already waits for g3's.
    nodes[3] = N::task("demo.hub.g1.t")
        .touches(&[HUB])
        .after(&["demo.hub.g3.t"]);
    let rig = Rig::new(nodes);

    let order = ids(&busy(&rig.report("demo"), BUSY)["tasks"]);

    let wanted: Vec<String> = [2, 3, 1, 4, 5]
        .iter()
        .map(|g| format!("demo.hub.g{g}.t"))
        .collect();
    assert_eq!(order, wanted);
}

/// 300 tasks in 30 goals: each goal asks the next for a hook, ten names are
/// made once in every goal, and each of ten files is touched by thirty tasks.
fn large() -> Vec<N> {
    let mut nodes = vec![N::goal("demo")];
    for g in 0..30 {
        let goal = format!("demo.g{g}");
        let line = format!("demo.g{} supplies the hook `onEvent{g}`", (g + 1) % 30);
        nodes.push(N::goal(&goal).says(&[line.as_str()]));
        for t in 0..10 {
            let id = format!("{goal}.t{t}");
            let own = format!("src/{id}.rs");
            let hub = format!("src/hub{t}.rs");
            let widget = format!("Widget{g}x{t}");
            let shared = format!("Shared{t}");
            let used = format!("onEvent{}", (g + t) % 30);
            nodes.push(
                N::task(&id)
                    .touches(&[own.as_str(), hub.as_str()])
                    .creates(&[widget.as_str(), shared.as_str()])
                    .uses(&[used.as_str()]),
            );
        }
    }
    nodes
}

fn timed(run: impl FnOnce()) -> Duration {
    let started = Instant::now();
    run();
    started.elapsed()
}

/// One of ten tries takes under a second more than `base` does: a busy machine
/// can slow most of them, and code that is too slow passes none.
#[track_caller]
fn assert_adds_under_a_second(base: impl Fn(), run: impl Fn()) {
    let mut tries = Vec::new();
    while tries.len() < 10 {
        let (before, took) = (timed(&base), timed(&run));
        if took < before + Duration::from_secs(1) {
            return;
        }
        tries.push((before, took));
    }
    panic!("too slow each time; (base, run): {tries:?}");
}

#[test]
fn a_plan_of_300_tasks_with_joins_and_busy_files_is_computed_in_under_a_second() {
    let rig = Rig::new(large());
    let root = rig.abs("");
    let tree = Tree::build(&Repository::new(root.clone()).scan());
    let links = link_all(&tree, &rig.sources, &root);
    let computed = compute(&tree, &links, &HashMap::new());
    assert!(!computed.joins().is_empty());
    assert_eq!(computed.busy_files().len(), 10);

    assert_adds_under_a_second(
        || (),
        || {
            compute(&tree, &links, &HashMap::new());
        },
    );
}

// Any read of this plan also works out its conflicts, which is slow in a debug
// build and no part of the joins; so the limit is on what the listing adds. The
// finding of joins and busy files is timed by the test above.
#[test]
fn listing_the_joins_of_a_plan_of_300_tasks_adds_under_a_second_to_a_read_of_it() {
    let rig = Rig::new(large());
    let report = rig.report("demo");
    assert!(!list(&report, "joins").is_empty());
    assert_eq!(list(&report, "busy_files").len(), 10);

    assert_adds_under_a_second(
        || {
            rig.ok("lambert.list", json!({}));
        },
        || {
            rig.report("demo");
        },
    );
}

// ---------------------------------------------------------------------------
// L5-10: extra tasks for a join
// ---------------------------------------------------------------------------

/// The plan of [`twice`] brought up to `total` tasks.
fn sized(total: usize) -> Vec<N> {
    let mut nodes = twice();
    nodes.push(N::goal("demo.more"));
    for i in 3..total {
        nodes.push(N::task(&format!("demo.more.t{i}")));
    }
    nodes
}

fn extra_task(id: &str) -> Value {
    json!({
        "parent_id": "demo", "node_id": id, "title": "Check the join", "grain": "task",
        "approach": {
            "summary": "Check the two meet.", "commits_to": ["one check"],
            "touches": [format!("src/{id}.rs")],
        },
        "done_when": "The check passes.",
        "for_join": TWICE,
    })
}

fn create_extra(rig: &Rig, n: usize) {
    rig.ok(
        "lambert.node_create",
        extra_task(&format!("demo.check-{n}")),
    );
}

#[test]
fn a_plan_of_40_tasks_takes_two_extra_tasks_and_refuses_the_third() {
    let rig = Rig::new(sized(40));

    create_extra(&rig, 1);
    create_extra(&rig, 2);

    assert_eq!(rig.front("demo.check-1")["for_join"], TWICE);
    assert_eq!(
        rig.report("demo")["counts"]["extra_tasks"],
        json!({ "used": 2, "limit": 2 })
    );
    let err = rig.refused(
        "lambert.node_create",
        extra_task("demo.check-3"),
        "join_task_limit",
    );
    assert_eq!(err.extra["count"], 2);
    assert_eq!(err.extra["limit"], 2);
    assert!(err.detail.contains("existing task"), "{}", err.detail);
}

#[test]
fn a_plan_of_5_tasks_takes_one_extra_task_by_create_or_update() {
    let rig = Rig::new(sized(5));

    rig.ok(
        "lambert.node_update",
        json!({ "node_id": THEME, "for_join": TWICE }),
    );
    assert_eq!(rig.front(THEME)["for_join"], TWICE);

    rig.refused(
        "lambert.node_create",
        extra_task("demo.check-1"),
        "join_task_limit",
    );
    rig.refused(
        "lambert.node_update",
        json!({ "node_id": PANEL, "for_join": TWICE }),
        "join_task_limit",
    );

    rig.ok(
        "lambert.node_update",
        json!({ "node_id": THEME, "for_join": null }),
    );
    assert!(rig.front(THEME)["for_join"].is_null());
    create_extra(&rig, 1);
}

// ---------------------------------------------------------------------------
// L5-11: stored files
// ---------------------------------------------------------------------------

const STORED: &str = "joins:\n  - key: \"made_twice:rust:Gone\"\n    answer: separate\n    \
                      by: tester\n    at: 2026-12-21\n    names: [Gone]\n    \
                      sides: [{node_id: demo.net.store, hash: abc123}]\n    reason: Fine.\n";

#[test]
fn stored_answers_survive_node_update_and_resolve_unchanged() {
    let net = N {
        extra: STORED.to_string(),
        ..N::goal("demo.net").touches(&["src/shared.rs"])
    };
    let rig = Rig::new(vec![
        N::goal("demo"),
        N::goal("demo.ui").touches(&["src/shared.rs"]),
        N::task("demo.ui.panel"),
        net,
        N::task("demo.net.store"),
    ]);

    rig.ok(
        "lambert.node_update",
        json!({ "node_id": "demo.net", "title": "Renamed" }),
    );
    assert!(
        rig.file("demo.net").contains(STORED),
        "{}",
        rig.file("demo.net")
    );

    rig.ok(
        "lambert.resolve",
        json!({ "node_id": "demo", "between": ["demo.net", "demo.ui"], "kind": "reorder",
                "first": "demo.ui" }),
    );
    let after = rig.file("demo.net");
    assert!(
        after.contains("demo.ui"),
        "resolve edited the file: {after}"
    );
    assert!(after.contains(STORED), "{after}");
}

// ---------------------------------------------------------------------------
// L6: warnings about what pull requests added
// ---------------------------------------------------------------------------

const BUILT_STORE: &str = "demo.net.store";

fn url(number: u32) -> String {
    pr_url("owner/repo", number)
}

/// Two tasks in different goals with one pull request each, and a goal that has
/// no part in it.
fn built() -> Vec<N> {
    vec![
        N::goal("demo"),
        N::goal("demo.ui"),
        N::task(PANEL).pr(1),
        N::goal("demo.net"),
        N::task(BUILT_STORE).pr(2),
        N::goal("demo.cli"),
    ]
}

fn types(file: &str, names: &[&str]) -> Vec<PrName> {
    names
        .iter()
        .map(|n| added_name(NameKind::Type, n, file))
        .collect()
}

/// A host where pull request `n` is open and added `prs[n - 1]` at `head`.
fn added_at(head: &str, prs: &[Vec<PrName>]) -> FakeSources {
    prs.iter()
        .zip(1..)
        .fold(FakeSources::new(), |host, (names, n)| {
            host.with_pr(pr_facts(&url(n), PrStatus::Open))
                .with_names(&url(n), checked(head, pr_names(names.clone())))
        })
}

/// Both pull requests added `Ledger`.
fn ledger_twice() -> FakeSources {
    added_at(
        "h1",
        &[
            types("src/panel.rs", &["Ledger"]),
            types("src/store.rs", &["Ledger"]),
        ],
    )
}

#[track_caller]
fn pr_warning(rig: &Rig) -> Value {
    let report = rig.report("demo");
    let warnings = list(&report, "pr_warnings");
    assert_eq!(warnings.len(), 1, "{report}");
    warnings[0].clone()
}

fn answer_warning(key: &Value, answer: &str, reason: Option<&str>) -> Value {
    let mut args = json!({ "node_id": "demo", "join": key, "answer": answer });
    if let Some(reason) = reason {
        args["reason"] = json!(reason);
    }
    args
}

#[track_caller]
fn assert_pr_attention(rig: &Rig, id: &str, wanted: bool) {
    let attention = ids(&rig.get(id)["attention"]);
    assert_eq!(
        attention.contains(&"pr_warning".to_string()),
        wanted,
        "{id}: {attention:?}"
    );
}

fn statuses(rig: &Rig) -> Vec<Value> {
    [
        "demo",
        "demo.ui",
        PANEL,
        "demo.net",
        BUILT_STORE,
        "demo.cli",
    ]
    .iter()
    .map(|id| rig.get(id)["status"].clone())
    .collect()
}

#[test]
fn lambert_joins_lists_a_pr_warning_with_its_prs_its_names_and_how_to_answer() {
    let rig = Rig::with(built(), ledger_twice());

    let found = pr_warning(&rig);

    assert_eq!(found["kind"], "added_twice", "{found}");
    assert_eq!(found["state"], "open");
    assert_eq!(found["tasks"], json!([BUILT_STORE, PANEL]));
    let mut prs = list(&found, "prs").clone();
    prs.sort_by_key(|p| p["number"].as_u64());
    assert_eq!(
        json!(prs),
        json!([{ "url": url(1), "number": 1 }, { "url": url(2), "number": 2 }])
    );
    let name = &list(&found, "names")[0];
    assert_eq!(name["kind"], "type", "{found}");
    assert_eq!(name["name"], "Ledger");
    assert_eq!(name["language"], "rust");
    assert_eq!(list(name, "files").len(), 2);
    assert!(found["line"].is_string() && found["key"].is_string());
    assert_eq!(found["settle"]["tool"], "lambert.join_settle", "{found}");
    assert_eq!(found["settle"]["args"]["join"], found["key"]);
    assert_eq!(rig.report("demo")["counts"]["prs_not_checked"], 0);
}

#[test]
fn a_pr_warning_is_listed_for_every_goal_above_one_of_its_tasks_and_no_other() {
    let rig = Rig::with(built(), ledger_twice());

    for goal in ["demo", "demo.ui", "demo.net"] {
        assert_eq!(list(&rig.report(goal), "pr_warnings").len(), 1, "{goal}");
    }
    assert_eq!(rig.report("demo.cli")["pr_warnings"], json!([]));
}

// L6-8
#[test]
fn a_pr_warning_changes_no_status_and_answering_it_removes_its_attention() {
    let without_names = Rig::with(
        built(),
        FakeSources::new()
            .with_pr(pr_facts(&url(1), PrStatus::Open))
            .with_pr(pr_facts(&url(2), PrStatus::Open)),
    );
    let rig = Rig::with(built(), ledger_twice());
    assert_eq!(statuses(&rig), statuses(&without_names));
    let raised = ["demo", "demo.ui", PANEL, "demo.net", BUILT_STORE];
    for id in raised {
        assert_pr_attention(&rig, id, true);
    }
    assert_pr_attention(&rig, "demo.cli", false);

    let key = pr_warning(&rig)["key"].clone();
    rig.settle(answer_warning(&key, "separate", Some("Two ledgers.")));

    for id in raised {
        assert_pr_attention(&rig, id, false);
        assert!(rig.get(id).get("pr_warnings").is_none(), "{id}");
    }
    assert_eq!(statuses(&rig), statuses(&without_names));
    assert_eq!(rig.report("demo")["pr_warnings"], json!([]));
    let all = rig.full_report("demo");
    assert_eq!(list(&all, "pr_warnings")[0]["state"], "answered", "{all}");
    let stored = rig.front("demo")["joins"].clone();
    assert_eq!(stored[0]["key"], key, "{stored}");
    assert_eq!(stored[0]["answer"], "separate", "{stored}");
    let view = rig.engine.read_view(&rig.sources).unwrap();
    for check in view.pr_checks().values() {
        assert!(matches!(check.state, CheckState::Clean));
        assert!(check.warnings.is_empty());
    }
}

#[test]
fn a_name_never_added_is_answered_with_dropped_and_a_reason_and_nothing_else() {
    let mut nodes = built();
    nodes[2] = N::task(PANEL).creates(&["Ledger"]).pr(1);
    let rig = Rig::with(nodes, added_at("h1", &[Vec::new(), Vec::new()]));
    let found = pr_warning(&rig);
    assert_eq!(found["kind"], "never_appeared", "{found}");
    assert!(found["names"][0]["kind"].is_null(), "{found}");
    assert_eq!(found["names"][0]["name"], "Ledger");
    let key = found["key"].clone();

    for (answer, reason) in [("separate", Some("R.")), ("dropped", None)] {
        rig.refused(
            "lambert.join_settle",
            answer_warning(&key, answer, reason),
            "invalid_args",
        );
    }
    rig.settle(answer_warning(
        &key,
        "dropped",
        Some("Not needed after all."),
    ));

    assert_eq!(rig.report("demo")["pr_warnings"], json!([]));
    assert_pr_attention(&rig, PANEL, false);
    let stored = rig.front("demo.ui")["joins"].clone();
    assert_eq!(stored[0]["answer"], "dropped", "{stored}");
}

#[test]
fn a_name_added_twice_takes_neither_dropped_nor_an_owner_and_needs_a_reason() {
    let rig = Rig::with(built(), ledger_twice());
    let key = pr_warning(&rig)["key"].clone();

    let mut owner = answer_warning(&key, "owner", None);
    owner["owner"] = json!(PANEL);
    for args in [
        answer_warning(&key, "dropped", Some("R.")),
        answer_warning(&key, "separate", None),
        owner,
    ] {
        rig.refused("lambert.join_settle", args, "invalid_args");
    }
}

#[test]
fn dropped_is_refused_on_an_ordinary_join() {
    let rig = Rig::new(twice());

    rig.refused(
        "lambert.join_settle",
        settle_args("dropped", json!({ "reason": "R." })),
        "invalid_args",
    );
}

#[test]
fn an_answered_pr_warning_opens_again_when_a_sides_approach_changes() {
    let rig = Rig::with(built(), ledger_twice());
    let key = pr_warning(&rig)["key"].clone();
    rig.settle(answer_warning(&key, "separate", Some("Two ledgers.")));

    rig.write(&N {
        summary: "Do the probe work another way.",
        ..N::task(BUILT_STORE).pr(2)
    });

    let found = pr_warning(&rig);
    assert_eq!(found["state"], "reopened", "{found}");
    assert_eq!(found["key"], key);
    assert_pr_attention(&rig, BUILT_STORE, true);
}

#[test]
fn a_later_push_asks_again_only_when_it_adds_a_new_name_to_the_warning() {
    let mut rig = Rig::with(built(), ledger_twice());
    let key = pr_warning(&rig)["key"].clone();
    rig.settle(answer_warning(&key, "separate", Some("Two ledgers.")));

    rig.sources = added_at(
        "h2",
        &[
            types("src/panel.rs", &["Ledger", "OnlyPanel"]),
            types("src/moved_store.rs", &["Ledger"]),
        ],
    );
    assert_eq!(rig.report("demo")["pr_warnings"], json!([]));
    assert_pr_attention(&rig, PANEL, false);

    rig.sources = added_at(
        "h3",
        &[
            types("src/panel.rs", &["Ledger", "Shelf"]),
            types("src/store.rs", &["Ledger", "Shelf"]),
        ],
    );
    let found = pr_warning(&rig);
    assert_ne!(found["state"], "answered", "{found}");
    assert_pr_attention(&rig, PANEL, true);
}

#[test]
fn a_name_two_tasks_were_answered_to_keep_separate_is_not_a_pr_warning() {
    let mut nodes = twice();
    nodes[2] = panel().pr(1);
    nodes[6] = store().pr(2);
    let rig = Rig::with(
        nodes,
        added_at(
            "h1",
            &[
                types("src/panel.rs", &["PanelState"]),
                types("src/store.rs", &["PanelState"]),
            ],
        ),
    );
    assert_eq!(list(&rig.report("demo"), "pr_warnings").len(), 1);

    rig.settle(separate());

    assert_eq!(rig.full_report("demo")["pr_warnings"], json!([]));
    assert_pr_attention(&rig, PANEL, false);
}

// ---------------------------------------------------------------------------
// L6-9: what a host reads back
// ---------------------------------------------------------------------------

#[test]
fn pr_checks_give_each_linked_prs_head_and_open_joins_and_no_unlinked_pr() {
    let mut nodes = twice();
    nodes[2] = panel().pr(1);
    nodes[3] = N::task(THEME).pr(2);
    let host = added_at("h7", &[types("src/panel.rs", &["PanelState"]), Vec::new()])
        .with_names(&url(99), checked("h9", pr_names(Vec::new())));
    let rig = Rig::with(nodes, host);

    let view = rig.engine.read_view(&rig.sources).unwrap();

    let checks = view.pr_checks();
    assert_eq!(checks.keys().cloned().collect::<Vec<_>>(), [url(1), url(2)]);
    for check in checks.values() {
        assert_eq!(check.head.as_deref(), Some("h7"));
    }
    let open: Vec<&str> = checks[&url(1)]
        .open_joins
        .iter()
        .map(|j| j.key.as_str())
        .collect();
    assert_eq!(open, [TWICE]);
    assert!(checks[&url(2)].open_joins.is_empty());
}

#[test]
fn the_prs_to_check_are_the_open_then_the_merged_ones_of_unfinished_plans() {
    let finished = N {
        status: "done",
        ..N::goal("shipped")
    };
    let dropped = N {
        status: "abandoned",
        ..N::goal("old")
    };
    let host = [
        (1, PrStatus::Merged),
        (2, PrStatus::Open),
        (3, PrStatus::Closed),
        (4, PrStatus::Open),
        (5, PrStatus::Merged),
    ]
    .into_iter()
    .fold(FakeSources::new(), |host, (n, status)| {
        host.with_pr(pr_facts(&url(n), status))
    })
    .with_job(job("job-5").state(JobState::Succeeded).pr_url(&url(5)));
    let rig = Rig::with(
        vec![
            N::goal("demo"),
            N::task("demo.merged").pr(1),
            N::task("demo.open").pr(2),
            N::task("demo.closed").pr(3),
            dropped,
            N::task("old.left").pr(4),
            finished,
            N {
                status: "done",
                ..N::task("shipped.it").jobs(&["job-5"])
            },
        ],
        host,
    );

    let view = rig.engine.read_view(&rig.sources).unwrap();

    for root in ["shipped", "old"] {
        let status = view.computed().node(root).unwrap().status;
        assert!(status.is_closed(), "{root}: {status:?}");
    }
    assert_eq!(view.pr_urls_to_check(), [url(2), url(1)]);
}

// ---------------------------------------------------------------------------
// L6-7: a host that says nothing about names
// ---------------------------------------------------------------------------

/// A host written before pull-request names: it has no `pr_names`.
struct NoNames(FakeSources);

impl LinkSources for NoNames {
    fn jobs(&self) -> &[JobFacts] {
        self.0.jobs()
    }

    fn doc_print(&self, path: &Path) -> Option<DocPrint> {
        self.0.doc_print(path)
    }

    fn canonical_pr(&self, raw: &str) -> Option<String> {
        self.0.canonical_pr(raw)
    }

    fn pr(&self, canonical_url: &str) -> Option<PrFacts> {
        self.0.pr(canonical_url)
    }
}

#[test]
fn a_host_that_cannot_supply_pr_names_has_every_pr_not_checked_and_none_clean() {
    let rig = Rig::unread(built(), FakeSources::new());
    let host = NoNames(ledger_twice());

    let report = call(
        &rig.engine,
        &host,
        "lambert.joins",
        &json!({ "node_id": "demo" }),
        OpContext {
            by: "tester",
            now: now(),
        },
    )
    .unwrap_or_else(|e| panic!("{}", e.to_json()));
    let view = rig.engine.read_view(&host).unwrap();

    assert_eq!(report["counts"]["prs_not_checked"], 2, "{report}");
    assert_eq!(report["pr_warnings"], json!([]));
    assert_eq!(view.pr_checks().len(), 2);
    for check in view.pr_checks().values() {
        assert!(matches!(check.state, CheckState::NotChecked));
        assert!(check.why.as_deref().is_some_and(|w| !w.is_empty()));
    }
}

#[test]
fn a_dotted_setting_key_answered_as_separate_is_not_a_pr_warning() {
    let mut nodes = twice();
    nodes[2] = N::task(PANEL).creates(&["panel.width"]).pr(1);
    nodes[6] = N::task(STORE).creates(&["panel.width"]).pr(2);
    let width = |file: &str| vec![added_name(NameKind::Setting, "panel.width", file)];
    let rig = Rig::with(
        nodes,
        added_at("h1", &[width("src/panel.rs"), width("src/store.rs")]),
    );
    let pairs = |report: Value| {
        let all = list(&report, "pr_warnings");
        all.iter().filter(|w| w["kind"] == "added_twice").count()
    };
    assert_eq!(pairs(rig.report("demo")), 1);

    rig.settle(json!({
        "node_id": "demo",
        "join": "made_twice:rust:panel.width",
        "answer": "separate",
        "reason": "Two widths.",
    }));

    assert_eq!(pairs(rig.full_report("demo")), 0);
}

// L6: one name added by three or more tasks

const SHELF_TASK: &str = "demo.cli.shelf";
const LIST_TASK: &str = "demo.cli.list";

/// [`built`] with two more tasks and their pull requests, 3 and 4.
fn built_by_four() -> Vec<N> {
    let mut nodes = built();
    nodes.push(N::task(SHELF_TASK).pr(3));
    nodes.push(N::task(LIST_TASK).pr(4));
    nodes
}

/// A host where the first three pull requests added `Ledger`, and the fourth
/// added `fourth`.
fn ledger_thrice(head: &str, fourth: &[&str]) -> FakeSources {
    added_at(
        head,
        &[
            types("src/panel.rs", &["Ledger"]),
            types("src/store.rs", &["Ledger"]),
            types("src/shelf.rs", &["Ledger"]),
            types("src/list.rs", fourth),
        ],
    )
}

#[test]
fn a_warning_about_three_tasks_is_answered_once_with_separate_and_the_answer_holds() {
    let mut rig = Rig::with(built_by_four(), ledger_thrice("h1", &[]));
    let found = pr_warning(&rig);
    assert_eq!(found["kind"], "added_twice", "{found}");
    assert_eq!(found["tasks"], json!([SHELF_TASK, BUILT_STORE, PANEL]));
    assert_eq!(list(&found, "prs").len(), 3, "{found}");
    assert_eq!(found["settle"]["args"]["answer"], "separate", "{found}");

    rig.settle(answer_warning(
        &found["key"],
        "separate",
        Some("Three ledgers."),
    ));

    assert_eq!(rig.report("demo")["pr_warnings"], json!([]));
    for id in [PANEL, BUILT_STORE, SHELF_TASK] {
        assert_pr_attention(&rig, id, false);
    }
    rig.sources = ledger_thrice("h2", &["Unrelated"]);
    assert_eq!(rig.report("demo")["pr_warnings"], json!([]));
}

#[test]
fn an_answered_warning_about_three_tasks_reopens_when_a_fourth_adds_the_name() {
    let mut rig = Rig::with(built_by_four(), ledger_thrice("h1", &[]));
    let key = pr_warning(&rig)["key"].clone();
    rig.settle(answer_warning(&key, "separate", Some("Three ledgers.")));

    rig.sources = ledger_thrice("h2", &["Ledger"]);

    let found = pr_warning(&rig);
    assert_eq!(found["state"], "reopened", "{found}");
    assert_eq!(found["key"], key, "{found}");
    assert_eq!(
        found["tasks"],
        json!([LIST_TASK, SHELF_TASK, BUILT_STORE, PANEL])
    );
    assert_pr_attention(&rig, LIST_TASK, true);
}
