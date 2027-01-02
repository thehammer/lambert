//! The JSON shapes of the board, stated as tests: the list row, the node
//! answer (with its optional context, body and children) and the list envelope.
//!
//! Every test writes its own tiny repository into a temp dir (root `cx` and
//! whatever nodes it needs), scans, links and computes it, and then reads the
//! rendered JSON from the outside. Fields that merely mirror another public
//! API (computed status, the gate report, the conflict report) are compared to
//! that API's own serialisation, so these tests state which facts appear, not
//! how they are computed.

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use common::{
    added_name, checked, job, pr_facts, pr_names, pr_url, FakeSources, JobFactsExt, PrFactsExt,
};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::conflicts::conflicts;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::gate::{check, MAX_PRODUCTION_FILES};
use lambert_core::history::HistoryEntry;
use lambert_core::links::{link_all, Links};
use lambert_core::pr_names::NameKind;
use lambert_core::render::{
    list_json, node_json, row_json, with_ancestors, with_children, NodeJsonInput,
};
use lambert_core::scan::{Repository, Unregistered, UnregisteredReason};
use lambert_core::sources::{JobState, Landed, PrStatus};
use lambert_core::status::{compute, Computed, FrameRunState, FrameRunView, Reason};
use lambert_core::tree::Tree;
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Fixture builders
// ---------------------------------------------------------------------------

fn flow(items: &[&str]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|i| serde_json::to_string(i).unwrap())
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn parent_of(id: &str) -> &str {
    id.rsplit_once('.').map_or("cx", |(p, _)| p)
}

fn approach(summary: &str, touches: &[&str]) -> String {
    format!(
        "approach:\n  summary: {summary}\n  commits_to: [one pass]\n  touches: {}\n  \
         interfaces:\n    changes: []\n    uses: []\n  constraints_read: [cx]\n  \
         committed_at: 2026-12-05\n",
        flow(touches)
    )
}

const OPERATOR_BLOCK: &str = "blocked_on: [\"operator\"]\nblocked_reason: Waiting on a decision.\n";

const QUESTION_BLOCK: &str = "blocked_on: [\"question:q-store\"]\nblocked_reason:\n  \
     question_id: q-store\n  what: Which store should hold the data?\n  context: Two options.\n  \
     options:\n    - label: file\n      summary: Keep flat files.\n    - label: db\n      \
     summary: Use a database.\n";

fn text(id: &str, grain: &str, status: &str, parent: Option<&str>, extra: &str) -> String {
    let parent = parent.map_or("null".to_string(), str::to_string);
    format!(
        "---\nnode_id: {id}\ntitle: Probe {id}\ngrain: {grain}\nstatus: {status}\n\
         parent_id: {parent}\n{extra}created: 2026-12-03\nupdated: 2026-12-05\n---\n# {id}\n"
    )
}

/// A task with its own approach (touching `src/<id>.rs`) and a done-when.
fn task(id: &str, status: &str, extra: &str) -> (String, String) {
    let file = format!("src/{id}.rs");
    task_touching(id, status, &[file.as_str()], extra)
}

fn task_touching(id: &str, status: &str, touches: &[&str], extra: &str) -> (String, String) {
    let body = format!(
        "{extra}{}done_when: The probe is done.\n",
        approach("Do the probe work in one pass.", touches)
    );
    (
        id.to_string(),
        text(id, "task", status, Some(parent_of(id)), &body),
    )
}

fn goal(id: &str, status: &str, extra: &str) -> (String, String) {
    (
        id.to_string(),
        text(id, "goal", status, Some(parent_of(id)), extra),
    )
}

fn root_with(extra: &str) -> (String, String) {
    ("cx".to_string(), text("cx", "goal", "ready", None, extra))
}

struct Env {
    dir: TempDir,
    tree: Tree,
    links: Links,
    computed: Computed,
    none: HashMap<String, Vec<Reason>>,
}

fn put(root: &Path, id: &str, content: &str) {
    if id == "cx" {
        let prds = root.join("docs/prds");
        fs::create_dir_all(&prds).unwrap();
        fs::write(prds.join("cx.md"), content).unwrap();
    } else {
        let folder = root.join(".claude/lambert/nodes/cx");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(format!("{id}.md")), content).unwrap();
    }
}

/// Build the repository from `(id, file text)` pairs (the root `cx` is added
/// plain unless the pairs include it).
fn env_with(files: Vec<(String, String)>, fake: &FakeSources) -> Env {
    let dir = tempfile::tempdir().unwrap();
    if !files.iter().any(|(id, _)| id == "cx") {
        let (id, t) = root_with("");
        put(dir.path(), &id, &t);
    }
    for (id, t) in &files {
        put(dir.path(), id, t);
    }
    let snap = Repository::new(dir.path().to_path_buf()).scan();
    assert!(
        snap.unregistered.is_empty(),
        "fixture has unregistered files: {:?}",
        snap.unregistered
    );
    let tree = Tree::build(&snap);
    let links = link_all(&tree, fake, dir.path());
    let computed = compute(&tree, &links, &HashMap::new());
    Env {
        dir,
        tree,
        links,
        computed,
        none: HashMap::new(),
    }
}

fn env(files: Vec<(String, String)>) -> Env {
    env_with(files, &FakeSources::new())
}

fn row_with(e: &Env, id: &str, attention: &HashMap<String, Vec<Reason>>) -> Value {
    row_json(id, &e.tree, &e.computed, &e.links, attention)
}

fn row(e: &Env, id: &str) -> Value {
    row_with(e, id, &e.none)
}

fn input<'a>(
    e: &'a Env,
    id: &'a str,
    attention: &'a HashMap<String, Vec<Reason>>,
) -> NodeJsonInput<'a> {
    NodeJsonInput {
        id,
        tree: &e.tree,
        computed: &e.computed,
        links: &e.links,
        attention,
        include_context: false,
        include_body: false,
        depth: 0,
        frame_run: None,
        history: Vec::new(),
        body: "",
    }
}

fn ids_of(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("not an array: {v}"))
        .iter()
        .map(|x| x["node_id"].as_str().unwrap().to_string())
        .collect()
}

/// A goal `cx.g` with two tasks, shared by several tests.
fn small_tree() -> Vec<(String, String)> {
    vec![
        goal(
            "cx.g",
            "ready",
            &approach("Split the probe in two.", &["src/g/"]),
        ),
        task("cx.g.a", "ready", ""),
        task("cx.g.b", "ready", ""),
    ]
}

// ---------------------------------------------------------------------------
// L4d-1: the list row
// ---------------------------------------------------------------------------

#[test]
fn a_row_carries_every_row_field() {
    let e = env(small_tree());
    let r = row(&e, "cx.g");
    for key in [
        "node_id",
        "title",
        "grain",
        "status",
        "parent_id",
        "priority",
        "tags",
        "path",
        "progress",
        "first_try",
        "activity",
        "ready_tasks",
        "attention",
        "problems",
        "operator_question",
    ] {
        assert!(r.get(key).is_some(), "row lacks `{key}`: {r}");
    }
    assert_eq!(r["node_id"], "cx.g");
    assert_eq!(r["title"], "Probe cx.g");
    assert_eq!(r["grain"], "goal");
    assert_eq!(r["parent_id"], "cx");
}

#[test]
fn a_rows_computed_fields_equal_the_computed_values_of_the_node() {
    let e = env(small_tree());
    let nc = e.computed.node("cx.g").unwrap();
    let r = row(&e, "cx.g");
    assert_eq!(r["status"], serde_json::to_value(nc.status).unwrap());
    assert_eq!(r["progress"], serde_json::to_value(nc.progress).unwrap());
    assert_eq!(r["first_try"], serde_json::to_value(nc.first_try).unwrap());
    assert_eq!(r["activity"], serde_json::to_value(&nc.activity).unwrap());
    assert_eq!(r["ready_tasks"], json!(nc.ready_tasks));
    assert!(r["progress"]["total"].as_u64().unwrap() >= 2);
    assert!(r["activity"]["jobs_active"].is_number());
    assert!(r["activity"].get("last_activity_at").is_some());
}

#[test]
fn a_task_row_has_null_progress_and_first_try() {
    let e = env(small_tree());
    let r = row(&e, "cx.g.a");
    assert!(r["progress"].is_null());
    assert!(r["first_try"].is_null());
}

#[test]
fn a_rows_status_is_the_computed_status_in_kebab_case() {
    let fake = FakeSources::new().with_job(job("job-1").state(JobState::Running));
    let e = env_with(
        vec![
            goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
            task("cx.g.a", "ready", "mother_jobs: [\"job-1\"]\n"),
        ],
        &fake,
    );
    let r = row(&e, "cx.g.a");
    assert_eq!(r["status"], "in-progress");
    assert_eq!(r["activity"]["jobs_active"], 1);
}

#[test]
fn a_root_row_carries_priority_and_tags_and_other_rows_have_none() {
    let e = env(vec![
        root_with("priority: high\ntags: [alpha, beta-gamma]\n"),
        goal("cx.g", "ready", ""),
    ]);
    let root = row(&e, "cx");
    assert_eq!(root["priority"], "high");
    assert_eq!(root["tags"], json!(["alpha", "beta-gamma"]));
    assert!(root["parent_id"].is_null());
    let child = row(&e, "cx.g");
    assert!(child["priority"].is_null());
}

#[test]
fn a_rows_path_is_the_path_of_its_node_file() {
    let e = env(small_tree());
    let r = row(&e, "cx.g.a");
    let expected = e
        .tree
        .node("cx.g.a")
        .unwrap()
        .path
        .to_string_lossy()
        .to_string();
    assert_eq!(r["path"], json!(expected));
    assert!(r["path"].as_str().unwrap().ends_with("cx.g.a.md"));
}

#[test]
fn a_rows_attention_lists_the_reasons_for_the_node_in_snake_case_in_order() {
    let e = env(small_tree());
    let mut attention = HashMap::new();
    attention.insert(
        "cx.g.a".to_string(),
        vec![Reason::BlockedOnOperator, Reason::JobFailed],
    );
    assert_eq!(
        row_with(&e, "cx.g.a", &attention)["attention"],
        json!(["blocked_on_operator", "job_failed"])
    );
    assert_eq!(row_with(&e, "cx.g.b", &attention)["attention"], json!([]));
}

#[test]
fn a_rows_problems_name_structural_problems() {
    let e = env(vec![
        goal("cx.g", "ready", ""),
        goal("cx.orphan", "ready", "").clone_with_parent("cx.missing"),
    ]);
    assert_eq!(row(&e, "cx.orphan")["problems"], json!(["orphan"]));
    assert_eq!(row(&e, "cx.g")["problems"], json!([]));
}

#[test]
fn a_rows_problems_name_a_listed_job_the_host_does_not_know() {
    let e = env(vec![
        goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
        task("cx.g.a", "ready", "mother_jobs: [\"job-gone\"]\n"),
    ]);
    assert_eq!(row(&e, "cx.g.a")["problems"], json!(["job_missing"]));
}

#[test]
fn a_rows_problems_name_a_listed_plan_doc_that_does_not_exist() {
    let e = env(vec![
        goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
        task(
            "cx.g.a",
            "ready",
            "plan_docs: [\".claude/plans/nope.md\"]\n",
        ),
    ]);
    assert_eq!(row(&e, "cx.g.a")["problems"], json!(["plan_doc_missing"]));
}

// operator_question

#[test]
fn a_blocked_nodes_operator_question_is_its_own_reason_line() {
    let e = env(vec![
        goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
        task("cx.g.a", "blocked", OPERATOR_BLOCK),
    ]);
    assert_eq!(
        row(&e, "cx.g.a")["operator_question"],
        "Waiting on a decision."
    );
}

#[test]
fn a_question_object_shows_as_its_what() {
    let e = env(vec![
        goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
        task("cx.g.a", "blocked", QUESTION_BLOCK),
    ]);
    assert_eq!(
        row(&e, "cx.g.a")["operator_question"],
        "Which store should hold the data?"
    );
}

#[test]
fn a_goal_without_its_own_question_shows_the_first_waiting_descendant_in_child_order() {
    let e = env(vec![
        goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
        task("cx.g.a", "ready", ""),
        task("cx.g.b", "blocked", QUESTION_BLOCK),
        task("cx.g.c", "blocked", OPERATOR_BLOCK),
    ]);
    assert_eq!(
        row(&e, "cx.g")["operator_question"],
        "Which store should hold the data?"
    );
    assert_eq!(
        row(&e, "cx")["operator_question"],
        "Which store should hold the data?"
    );
}

#[test]
fn a_nodes_own_question_wins_over_a_descendants() {
    let e = env(vec![
        goal(
            "cx.g",
            "blocked",
            &format!("{}{}", OPERATOR_BLOCK, approach("Split.", &["src/g/"])),
        ),
        task("cx.g.a", "blocked", QUESTION_BLOCK),
    ]);
    assert_eq!(
        row(&e, "cx.g")["operator_question"],
        "Waiting on a decision."
    );
}

#[test]
fn operator_question_is_null_when_nothing_waits() {
    let e = env(small_tree());
    for id in ["cx", "cx.g", "cx.g.a"] {
        let r = row(&e, id);
        assert_eq!(r.get("operator_question"), Some(&Value::Null), "{id}");
    }
}

// open_joins

#[test]
fn open_joins_appear_on_rows_and_node_answers_only_when_there_are_some() {
    let creating = |id: &str| {
        let (id, text) = task(id, "ready", "");
        let text = text.replace(
            "    changes: []\n",
            "    creates: [PanelState]\n    changes: []\n",
        );
        (id, text)
    };
    let e = env(vec![
        goal("cx.g", "ready", ""),
        creating("cx.g.a"),
        task("cx.g.other", "ready", ""),
        goal("cx.h", "ready", ""),
        goal("cx.h.i", "ready", ""),
        creating("cx.h.i.b"),
    ]);
    let held = &e.computed.node("cx.g.a").unwrap().open_joins;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].key, "made_twice:rust:PanelState");
    let expected = json!([{ "key": held[0].key, "line": held[0].line }]);

    assert_eq!(row(&e, "cx.g.a")["open_joins"], expected);
    assert_eq!(
        node_json(input(&e, "cx.g.a", &e.none))["open_joins"],
        expected
    );
    assert!(row(&e, "cx.g.other").get("open_joins").is_none());
    let other = node_json(input(&e, "cx.g.other", &e.none));
    assert!(other.get("open_joins").is_none(), "{other}");
}

// ---------------------------------------------------------------------------
// L4d-2: children and ancestors
// ---------------------------------------------------------------------------

#[test]
fn with_children_adds_the_child_rows_in_the_same_shape() {
    let e = env(small_tree());
    let a = row(&e, "cx.g.a");
    let b = row(&e, "cx.g.b");
    let out = with_children(row(&e, "cx.g"), vec![a.clone(), b.clone()]);
    assert_eq!(out["children"], json!([a, b]));
    assert_eq!(out["node_id"], "cx.g");
    let keys = |v: &Value| {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    assert_eq!(keys(&out["children"][0]), keys(&row(&e, "cx.g")));
}

#[test]
fn with_ancestors_lists_id_and_title_from_the_root_down() {
    let e = env(small_tree());
    let out = with_ancestors(row(&e, "cx.g.a"), &e.tree, "cx.g.a");
    assert_eq!(
        out["ancestors"],
        json!([
            { "node_id": "cx", "title": "Probe cx" },
            { "node_id": "cx.g", "title": "Probe cx.g" },
        ])
    );
    assert_eq!(out["node_id"], "cx.g.a");
}

#[test]
fn a_root_has_no_ancestors() {
    let e = env(small_tree());
    let out = with_ancestors(row(&e, "cx"), &e.tree, "cx");
    assert_eq!(out["ancestors"], json!([]));
}

// ---------------------------------------------------------------------------
// L4d-3: context
// ---------------------------------------------------------------------------

fn context_tree() -> Vec<(String, String)> {
    let shared = ["src/shared.rs"];
    let accept = "resolution:\n  - with: cx.g.a\n    kind: accept\n    conflict: file\n    \
                  detail: Settled by hand.\n    at: 2026-12-21\n    reason: Accepted as is.\n";
    vec![
        goal(
            "cx.g",
            "ready",
            &approach("Split the probe in two.", &["src/g/"]),
        ),
        task_touching("cx.g.a", "ready", &shared, ""),
        task_touching("cx.g.b", "ready", &shared, accept),
        task_touching("cx.g.c", "ready", &shared, ""),
        goal("cx.g.d", "ready", ""),
    ]
}

#[test]
fn context_is_absent_unless_asked_for() {
    let e = env(context_tree());
    let out = node_json(input(&e, "cx.g.b", &e.none));
    assert!(out.get("context").is_none(), "{out}");
}

#[test]
fn context_lists_ancestors_nearest_first_with_their_approach() {
    let e = env(context_tree());
    let out = node_json(NodeJsonInput {
        include_context: true,
        ..input(&e, "cx.g.b", &e.none)
    });
    let anc = &out["context"]["ancestors"];
    assert_eq!(ids_of(anc), ["cx.g", "cx"]);
    assert_eq!(anc[0]["title"], "Probe cx.g");
    assert!(anc[0]["approach"]
        .to_string()
        .contains("Split the probe in two."));
}

#[test]
fn context_lists_siblings_with_their_approach_or_not_committed() {
    let e = env(context_tree());
    let out = node_json(NodeJsonInput {
        include_context: true,
        ..input(&e, "cx.g.b", &e.none)
    });
    let sib = &out["context"]["siblings"];
    assert_eq!(ids_of(sib), ["cx.g.a", "cx.g.c", "cx.g.d"]);
    assert!(sib[0]["approach"]
        .to_string()
        .contains("Do the probe work in one pass."));
    assert_eq!(sib[0]["title"], "Probe cx.g.a");
    assert_eq!(sib[2]["approach"], "not committed");
}

#[test]
fn context_carries_the_parents_conflicts_with_resolutions_and_the_unresolved_count() {
    let e = env(context_tree());
    let out = node_json(NodeJsonInput {
        include_context: true,
        ..input(&e, "cx.g.b", &e.none)
    });
    let report = &out["context"]["conflicts"];
    let expected = serde_json::to_value(conflicts(&e.tree, "cx.g")).unwrap();
    assert_eq!(report, &expected);
    // a-b is settled by b's accept entry; a-c and b-c are not.
    assert_eq!(report["unresolved"], 2);
    let all = report["conflicts"].as_array().unwrap();
    assert_eq!(all.len(), 3);
    let resolved: Vec<&Value> = all.iter().filter(|c| !c["resolution"].is_null()).collect();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0]["between"], json!(["cx.g.a", "cx.g.b"]));
    assert_eq!(resolved[0]["resolution"]["kind"], "accept");
}

// ---------------------------------------------------------------------------
// L4d-4: the node answer
// ---------------------------------------------------------------------------

#[test]
fn a_node_answer_carries_every_row_field() {
    let e = env(small_tree());
    let out = node_json(input(&e, "cx.g.a", &e.none));
    let r = row(&e, "cx.g.a");
    for (k, v) in r.as_object().unwrap() {
        assert_eq!(&out[k], v, "field `{k}`");
    }
}

#[test]
fn a_node_answer_carries_the_attention_reasons_it_was_given() {
    let e = env(small_tree());
    let mut attention = HashMap::new();
    attention.insert("cx.g.a".to_string(), vec![Reason::Stale]);
    let out = node_json(input(&e, "cx.g.a", &attention));
    assert_eq!(out["attention"], json!(["stale"]));
}

#[test]
fn a_node_answer_carries_every_front_matter_field() {
    let extra = "after: [\"cx.g.a\"]\nconflicts_with: [\"cx.g.a\"]\nframer_mode: stop_and_ask\n\
                 superseded_by: cx.g.z\nlineage:\n  session_id: sess-1\n  event_index: 4\n  epoch: 2\n\
                 resolution:\n  - with: cx.g.a\n    kind: accept\n    conflict: semantic\n    \
                 detail: Fine together.\n    at: 2026-12-21\n    reason: Reviewed.\n"
        .to_string()
        + OPERATOR_BLOCK;
    let e = env(vec![
        goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
        task("cx.g.a", "ready", ""),
        task("cx.g.rich", "blocked", &extra),
    ]);
    let out = node_json(input(&e, "cx.g.rich", &e.none));
    let stored = serde_json::to_value(&e.tree.node("cx.g.rich").unwrap().node).unwrap();
    // Status and blocked_on are the computed ones, and the three link lists are
    // the derived ones; everything else is the file's own value.
    let derived = ["status", "blocked_on", "mother_jobs", "prs", "plan_docs"];
    for (k, v) in stored.as_object().unwrap() {
        if derived.contains(&k.as_str()) {
            continue;
        }
        assert_eq!(&out[k], v, "front-matter field `{k}`");
    }
    assert_eq!(out["after"], json!(["cx.g.a"]));
    assert_eq!(out["done_when"], "The probe is done.");
    assert_eq!(out["framer_mode"], "stop_and_ask");
    assert_eq!(out["superseded_by"], "cx.g.z");
    assert_eq!(out["lineage"]["session_id"], "sess-1");
    assert_eq!(out["lineage"]["epoch"], 2);
    assert_eq!(out["created"], "2026-12-03");
    assert_eq!(out["updated"], "2026-12-05");
    assert_eq!(out["blocked_reason"], "Waiting on a decision.");
    assert_eq!(out["resolution"][0]["kind"], "accept");
    assert!(out["approach"]
        .to_string()
        .contains("Do the probe work in one pass."));
}

#[test]
fn a_node_answers_blocked_on_is_the_computed_one() {
    // `cx.g.b` comes after `cx.g.a`, which is not done: the computed blocked_on
    // names it even though the file does not.
    let e = env(vec![
        goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
        task("cx.g.a", "ready", ""),
        task("cx.g.b", "ready", "after: [\"cx.g.a\"]\n"),
    ]);
    let computed = e.computed.node("cx.g.b").unwrap().blocked_on.clone();
    assert!(computed.contains(&"cx.g.a".to_string()));
    let out = node_json(input(&e, "cx.g.b", &e.none));
    assert_eq!(out["blocked_on"], json!(computed));
}

#[test]
fn a_node_answer_has_the_path_of_the_node_file() {
    let e = env(small_tree());
    let out = node_json(input(&e, "cx.g.a", &e.none));
    let expected = e
        .tree
        .node("cx.g.a")
        .unwrap()
        .path
        .to_string_lossy()
        .to_string();
    assert_eq!(out["path"], json!(expected));
}

#[test]
fn the_body_is_omitted_unless_include_body_is_set() {
    let e = env(small_tree());
    let without = node_json(NodeJsonInput {
        body: "Some prose.",
        ..input(&e, "cx.g.a", &e.none)
    });
    assert!(without.get("body").is_none(), "{without}");
    assert!(without.get("prd_body").is_none(), "{without}");
    let with = node_json(NodeJsonInput {
        include_body: true,
        body: "Some prose.",
        ..input(&e, "cx.g.a", &e.none)
    });
    assert_eq!(with["body"], "Some prose.");
}

#[test]
fn a_roots_body_is_called_prd_body() {
    let e = env(small_tree());
    let out = node_json(NodeJsonInput {
        include_body: true,
        body: "The PRD text.",
        ..input(&e, "cx", &e.none)
    });
    assert_eq!(out["prd_body"], "The PRD text.");
    assert!(out.get("body").is_none(), "{out}");
    let hidden = node_json(NodeJsonInput {
        body: "The PRD text.",
        ..input(&e, "cx", &e.none)
    });
    assert!(hidden.get("prd_body").is_none(), "{hidden}");
}

#[test]
fn depth_zero_omits_children() {
    let e = env(small_tree());
    let out = node_json(input(&e, "cx.g", &e.none));
    assert!(out.get("children").is_none(), "{out}");
}

#[test]
fn depth_one_lists_direct_children_as_rows_without_their_own_children() {
    let e = env(small_tree());
    let out = node_json(NodeJsonInput {
        depth: 1,
        ..input(&e, "cx", &e.none)
    });
    assert_eq!(out["children"], json!([row(&e, "cx.g")]));
    assert!(out["children"][0].get("children").is_none());
}

#[test]
fn depth_two_nests_grandchildren_as_rows() {
    let e = env(small_tree());
    let out = node_json(NodeJsonInput {
        depth: 2,
        ..input(&e, "cx", &e.none)
    });
    let kids = &out["children"][0]["children"];
    assert_eq!(ids_of(kids), ["cx.g.a", "cx.g.b"]);
    assert_eq!(kids[0], row(&e, "cx.g.a"));
}

#[test]
fn a_tasks_gate_states_the_file_limit_and_carries_the_gate_report() {
    let e = env(vec![
        goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
        task("cx.g.ok", "ready", ""),
        task_touching(
            "cx.g.wide",
            "ready",
            &[
                "a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs", "g.rs", "h.rs", "i.rs",
            ],
            "",
        ),
    ]);
    for id in ["cx.g.ok", "cx.g.wide"] {
        let out = node_json(input(&e, id, &e.none));
        let f = e.tree.node(id).unwrap();
        assert_eq!(
            out["gate"]["max_production_files"], MAX_PRODUCTION_FILES,
            "{id}"
        );
        assert_eq!(
            out["gate"]["report"],
            serde_json::to_value(check(&f.node, f.body_has_open_question)).unwrap(),
            "{id}"
        );
    }
    let ok = node_json(input(&e, "cx.g.ok", &e.none));
    assert_eq!(ok["gate"]["report"]["passes"], true);
    let wide = node_json(input(&e, "cx.g.wide", &e.none));
    assert_eq!(wide["gate"]["report"]["passes"], false);
}

#[test]
fn an_unestimated_tasks_gate_report_warns_not_estimated_and_an_estimated_ones_does_not() {
    let sized = format!(
        "{}  estimated_lines: 40\ndone_when: The probe is done.\n",
        approach("Do the probe work in one pass.", &["src/sized.rs"])
    );
    let e = env(vec![
        goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
        task("cx.g.bare", "ready", ""),
        (
            "cx.g.sized".to_string(),
            text("cx.g.sized", "task", "ready", Some("cx.g"), &sized),
        ),
    ]);

    let bare = node_json(input(&e, "cx.g.bare", &e.none));
    assert_eq!(
        bare["gate"]["report"]["warnings"],
        json!(["not estimated"]),
        "{bare}"
    );
    let sized = node_json(input(&e, "cx.g.sized", &e.none));
    let report = &sized["gate"]["report"];
    assert_eq!(report["passes"], true, "{sized}");
    assert!(report.get("warnings").is_none(), "{sized}");
}

#[test]
fn a_goals_gate_states_the_limit_but_has_no_report() {
    let e = env(small_tree());
    let out = node_json(input(&e, "cx.g", &e.none));
    assert_eq!(out["gate"]["max_production_files"], MAX_PRODUCTION_FILES);
    let report = out["gate"].get("report").unwrap_or(&Value::Null);
    assert!(report.is_null(), "{out}");
}

#[test]
fn the_frame_run_is_null_when_there_is_none() {
    let e = env(small_tree());
    let out = node_json(input(&e, "cx.g", &e.none));
    assert_eq!(out.get("frame_run"), Some(&Value::Null));
}

fn run_view(state: FrameRunState) -> FrameRunView {
    FrameRunView {
        run_id: "run-1".into(),
        node_id: "cx.g".into(),
        state,
        started_at: Utc.with_ymd_and_hms(2026, 12, 21, 15, 0, 0).unwrap(),
        finished_at: None,
    }
}

#[test]
fn a_frame_run_shows_its_view_fields() {
    let e = env(small_tree());
    let out = node_json(NodeJsonInput {
        frame_run: Some((run_view(FrameRunState::NeedsOperator), None)),
        ..input(&e, "cx.g", &e.none)
    });
    let fr = &out["frame_run"];
    assert_eq!(fr["run_id"], "run-1");
    assert_eq!(fr["node_id"], "cx.g");
    assert_eq!(fr["state"], "needs_operator");
    assert!(fr["started_at"].is_string());
    assert!(fr.get("proposal").is_none_or(Value::is_null), "{fr}");
}

#[test]
fn a_proposed_frame_run_carries_the_proposal_summary_it_was_given() {
    let e = env(small_tree());
    let summary = json!({ "children": 3, "note": "three tasks" });
    let out = node_json(NodeJsonInput {
        frame_run: Some((run_view(FrameRunState::Proposed), Some(summary.clone()))),
        ..input(&e, "cx.g", &e.none)
    });
    assert_eq!(out["frame_run"]["state"], "proposed");
    assert_eq!(out["frame_run"]["proposal"], summary);
}

#[test]
fn a_node_answer_lists_its_jobs_prs_and_plan_docs_with_how_they_were_linked() {
    let pr = "https://example.test/owner/repo/pull/7";
    let fake = FakeSources::new()
        .with_job(job("job-1").state(JobState::Running))
        .with_pr(common::pr_facts(pr, lambert_core::sources::PrStatus::Open));
    let e = env_with(
        vec![
            goal("cx.g", "ready", &approach("Split.", &["src/g/"])),
            task(
                "cx.g.a",
                "ready",
                &format!(
                    "mother_jobs: [\"job-1\"]\nprs: [\"{pr}\"]\n\
                     plan_docs: [\".claude/plans/nope.md\"]\n"
                ),
            ),
        ],
        &fake,
    );
    let out = node_json(input(&e, "cx.g.a", &e.none));
    assert_eq!(out["mother_jobs"][0]["id"], "job-1");
    assert_eq!(out["mother_jobs"][0]["state"], "running");
    assert_eq!(out["mother_jobs"][0]["linked_via"], "front_matter");
    assert_eq!(out["prs"][0]["url"], pr);
    assert_eq!(out["prs"][0]["status"], "open");
    assert_eq!(out["prs"][0]["linked_via"], "front_matter");
    assert_eq!(out["plan_docs"][0]["exists"], false);
    assert!(out["plan_docs"][0]["path"]
        .as_str()
        .unwrap()
        .ends_with(".claude/plans/nope.md"));
    let _ = &e.dir;
}

#[test]
fn a_node_answer_lists_the_history_entries_it_was_given() {
    let e = env(small_tree());
    let now = Utc.with_ymd_and_hms(2026, 12, 21, 15, 14, 3).unwrap();
    let entry = HistoryEntry::new(now, "cx.g.a", "operator", "status: ready -> blocked");
    let out = node_json(NodeJsonInput {
        history: vec![entry.clone()],
        ..input(&e, "cx.g.a", &e.none)
    });
    assert_eq!(
        out["history"],
        json!([serde_json::to_value(&entry).unwrap()])
    );
    assert_eq!(out["history"][0]["by"], "operator");
    let none = node_json(input(&e, "cx.g.b", &e.none));
    assert_eq!(none["history"], json!([]));
}

// ---------------------------------------------------------------------------
// L4d-5: the list envelope
// ---------------------------------------------------------------------------

#[test]
fn the_list_envelope_stamps_as_of_in_chicago_time() {
    let winter = Utc.with_ymd_and_hms(2026, 12, 21, 15, 14, 3).unwrap();
    let out = list_json(Vec::new(), &[], winter);
    assert_eq!(out["as_of"], "2026-12-21T09:14:03-06:00");
    let summer = Utc.with_ymd_and_hms(2026, 7, 1, 12, 0, 0).unwrap();
    assert_eq!(
        list_json(Vec::new(), &[], summer)["as_of"],
        "2026-07-01T07:00:00-05:00"
    );
}

#[test]
fn the_list_envelope_holds_the_rows_given_as_nodes() {
    let e = env(small_tree());
    let rows = vec![row(&e, "cx"), row(&e, "cx.g")];
    let out = list_json(
        rows.clone(),
        &[],
        Utc.with_ymd_and_hms(2026, 12, 21, 15, 0, 0).unwrap(),
    );
    assert_eq!(out["nodes"], json!(rows));
    assert_eq!(out["unregistered"], json!([]));
}

#[test]
fn unregistered_files_are_listed_with_path_snake_case_reason_and_detail() {
    let un = vec![
        Unregistered {
            path: "docs/prds/broken.md".into(),
            reason: UnregisteredReason::MissingField,
            field: Some("title".into()),
            detail: "title is required".into(),
        },
        Unregistered {
            path: "docs/prds/plain.md".into(),
            reason: UnregisteredReason::NoFrontMatter,
            field: None,
            detail: "the file has no front matter".into(),
        },
    ];
    let out = list_json(
        Vec::new(),
        &un,
        Utc.with_ymd_and_hms(2026, 12, 21, 15, 0, 0).unwrap(),
    );
    assert_eq!(
        out["unregistered"][0],
        json!({
            "path": "docs/prds/broken.md",
            "reason": "missing_field",
            "field": "title",
            "detail": "title is required",
        })
    );
    assert_eq!(
        out["unregistered"][1],
        json!({
            "path": "docs/prds/plain.md",
            "reason": "no_front_matter",
            "detail": "the file has no front matter",
        })
    );
    assert!(out["unregistered"][1].get("field").is_none());
}

// ---------------------------------------------------------------------------
// Local helper: re-parent a built file
// ---------------------------------------------------------------------------

trait Reparent {
    fn clone_with_parent(self, parent: &str) -> Self;
}

impl Reparent for (String, String) {
    fn clone_with_parent(self, parent: &str) -> Self {
        let (id, t) = self;
        let old = format!("parent_id: {}\n", parent_of(&id));
        let t = t.replace(&old, &format!("parent_id: {parent}\n"));
        (id, t)
    }
}

// ---------------------------------------------------------------------------
// L2: held and started-ahead tasks
// ---------------------------------------------------------------------------

/// A task that creates and uses the given names.
fn task_naming(id: &str, creates: &[&str], uses: &[&str]) -> (String, String) {
    let (id, text) = task(id, "ready", "");
    let text = text.replace(
        "    uses: []\n",
        &format!("    uses: {}\n    creates: {}\n", flow(uses), flow(creates)),
    );
    (id, text)
}

/// Goal `cx.a` (task `a1`, creating `Widget::new`) and goal `cx.b`, after it,
/// holding `b1`, which uses `uses`.
fn waiting_goals(uses: &[&str]) -> Vec<(String, String)> {
    vec![
        goal("cx.a", "ready", ""),
        task_naming("cx.a.a1", &["Widget::new"], &[]),
        goal("cx.b", "ready", "after: [\"cx.a\"]\n"),
        task_naming("cx.b.b1", &[], uses),
    ]
}

fn row_and_answer(e: &Env, id: &str) -> [Value; 2] {
    [row(e, id), node_json(input(e, id, &e.none))]
}

#[test]
fn a_held_task_shows_what_holds_it_over_which_names_and_why() {
    let e = env(waiting_goals(&["Widget::new"]));
    for out in row_and_answer(&e, "cx.b.b1") {
        assert_eq!(out["status"], "blocked", "{out}");
        let held = out["held_by"]
            .as_array()
            .unwrap_or_else(|| panic!("no held_by: {out}"));
        assert_eq!(held.len(), 1, "{out}");
        assert_eq!(held[0]["node_id"], "cx.a.a1");
        assert_eq!(held[0]["names"], json!(["Widget::new"]));
        assert!(!held[0]["why"].as_str().unwrap().is_empty());
        assert!(out.get("ahead_of").is_none(), "{out}");
        assert!(out.get("ahead_note").is_none(), "{out}");
    }
}

#[test]
fn a_task_held_by_unplanned_work_shows_no_names_and_says_it_has_not_been_planned() {
    let e = env(vec![
        goal("cx.a", "framing", ""),
        goal("cx.b", "ready", "after: [\"cx.a\"]\n"),
        task("cx.b.b1", "ready", ""),
    ]);
    let r = row(&e, "cx.b.b1");
    assert_eq!(r["held_by"][0]["node_id"], "cx.a", "{r}");
    assert_eq!(r["held_by"][0]["names"], json!([]));
    assert!(r["held_by"][0]["why"]
        .as_str()
        .unwrap()
        .contains("not been planned"));
}

#[test]
fn a_task_started_ahead_of_a_goal_says_so_in_a_list_and_a_note() {
    let e = env(waiting_goals(&["Other::thing"]));
    for out in row_and_answer(&e, "cx.b.b1") {
        assert_eq!(out["status"], "ready", "{out}");
        assert_eq!(out["ahead_of"], json!(["cx.a"]), "{out}");
        assert_eq!(out["ahead_note"], "started ahead of goal cx.a");
        assert!(out.get("held_by").is_none(), "{out}");
    }
}

#[test]
fn the_note_names_every_goal_a_task_has_started_ahead_of() {
    let e = env(vec![
        goal("cx.a", "ready", ""),
        task("cx.a.a1", "ready", ""),
        goal("cx.c", "ready", ""),
        task("cx.c.c1", "ready", ""),
        goal("cx.b", "ready", "after: [\"cx.a\", \"cx.c\"]\n"),
        task("cx.b.b1", "ready", ""),
    ]);
    let r = row(&e, "cx.b.b1");
    assert_eq!(r["ahead_of"], json!(["cx.a", "cx.c"]), "{r}");
    assert_eq!(r["ahead_note"], "started ahead of goal cx.a, goal cx.c");
}

#[test]
fn the_note_calls_an_awaited_task_a_task() {
    let e = env(vec![
        task("cx.x", "ready", ""),
        goal("cx.b", "ready", "after: [\"cx.x\"]\n"),
        task("cx.b.b1", "ready", ""),
    ]);
    let r = row(&e, "cx.b.b1");
    assert_eq!(r["ahead_of"], json!(["cx.x"]), "{r}");
    assert_eq!(r["ahead_note"], "started ahead of task cx.x");
}

#[test]
fn a_task_neither_held_nor_ahead_carries_none_of_the_three_keys() {
    let e = env(small_tree());
    for out in row_and_answer(&e, "cx.g.a") {
        for key in ["held_by", "ahead_of", "ahead_note"] {
            assert!(out.get(key).is_none(), "{key}: {out}");
        }
    }
}

// ---------------------------------------------------------------------------
// Why merged work does not count as done
// ---------------------------------------------------------------------------

/// `cx.g` with one task whose job succeeded and whose PR merged and `landed` so.
fn merged_env(landed: Landed) -> Env {
    let url = pr_url("owner/repo", 7);
    let fake = FakeSources::new()
        .with_job(job("j1").state(JobState::Succeeded).pr_url(&url))
        .with_pr(pr_facts(&url, PrStatus::Merged).landed(landed));
    env_with(
        vec![
            goal("cx.g", "ready", ""),
            task("cx.g.a", "ready", "mother_jobs: [\"j1\"]\n"),
        ],
        &fake,
    )
}

fn assert_not_done_because(landed: Landed, expected: &str) {
    let e = merged_env(landed);
    for id in ["cx.g.a", "cx.g"] {
        for shape in row_and_answer(&e, id) {
            assert_eq!(shape["not_done_because"], expected, "{id}: {shape}");
        }
    }
}

#[test]
fn a_merge_into_another_branch_is_explained_with_the_branch() {
    assert_not_done_because(
        Landed::No {
            branch: Some("feature/base".to_string()),
        },
        "merged, not on main (merged into feature/base)",
    );
}

#[test]
fn a_merge_off_main_with_no_known_branch_is_explained_without_one() {
    assert_not_done_because(Landed::No { branch: None }, "merged, not on main");
}

#[test]
fn a_merge_not_known_to_be_on_main_is_explained_with_why() {
    assert_not_done_because(
        Landed::Unknown {
            why: "offline".to_string(),
        },
        "merged; not known to be on main: offline",
    );
}

#[test]
fn a_node_done_on_main_carries_no_not_done_because_key() {
    let e = merged_env(Landed::Yes);
    for id in ["cx.g.a", "cx.g"] {
        for shape in row_and_answer(&e, id) {
            assert_eq!(shape["status"], "done");
            assert!(shape.get("not_done_because").is_none(), "{id}: {shape}");
        }
    }
}

// ---------------------------------------------------------------------------
// L6: pr_warnings
// ---------------------------------------------------------------------------

#[test]
fn pr_warnings_appear_on_rows_and_node_answers_only_when_there_are_some() {
    let url = |n: u32| pr_url("owner/repo", n);
    let fake = [(1, "src/cx.g.a.rs"), (2, "src/cx.g.b.rs")]
        .into_iter()
        .fold(FakeSources::new(), |host, (n, file)| {
            let names = pr_names(vec![added_name(NameKind::Type, "Ledger", file)]);
            host.with_pr(pr_facts(&url(n), PrStatus::Open))
                .with_names(&url(n), checked("h1", names))
        });
    let e = env(vec![
        goal("cx.g", "ready", ""),
        task("cx.g.a", "ready", "prs: [\"owner/repo#1\"]\n"),
        task("cx.g.b", "ready", "prs: [\"owner/repo#2\"]\n"),
        task("cx.g.other", "ready", ""),
    ]);
    let state = tempfile::tempdir().unwrap();
    let engine = Engine::open(EngineConfig {
        root: e.dir.path().to_path_buf(),
        state_dir: state.path().to_path_buf(),
        clock: Arc::new(FixedClock(
            Utc.with_ymd_and_hms(2026, 12, 22, 12, 0, 0).unwrap(),
        )),
        settings: LambertSettings::default(),
    })
    .expect("the engine opens");
    let view = engine.read_view(&fake).expect("the view is read");
    let row = |id: &str| {
        row_json(
            id,
            view.tree(),
            view.computed(),
            view.links(),
            view.attention(),
        )
    };
    let answer = |id: &str| {
        node_json(NodeJsonInput {
            id,
            tree: view.tree(),
            computed: view.computed(),
            links: view.links(),
            attention: view.attention(),
            include_context: false,
            include_body: false,
            depth: 0,
            frame_run: None,
            history: Vec::new(),
            body: "",
        })
    };

    let held = &view.computed().node("cx.g.a").unwrap().pr_warnings;
    assert_eq!(held.len(), 1);
    let expected = json!([{ "key": held[0].key, "line": held[0].line }]);
    assert_eq!(row("cx.g.a")["pr_warnings"], expected);
    assert_eq!(answer("cx.g.a")["pr_warnings"], expected);
    let attention = row("cx.g.a")["attention"].clone();
    assert!(
        attention.as_array().unwrap().contains(&json!("pr_warning")),
        "{attention}"
    );
    assert!(row("cx.g.other").get("pr_warnings").is_none());
    assert!(answer("cx.g.other").get("pr_warnings").is_none());
}
