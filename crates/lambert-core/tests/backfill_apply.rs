//! The backfill apply and undo rules (L8b), stated as tests: `backfill::apply`
//! writes the proposals (plus operator overrides) by prepending a front-matter
//! block to each PRD file, `backfill::undo` restores the exact prior bytes,
//! and an undo store is complete on disk before any file is touched.
//!
//! The rig is the one of `backfill_propose.rs`: a temp copy of the `backfill`
//! fixture, a separate temp state dir, a `FixedClock` and a scripted
//! `FakeSources` that fingerprints the five fixture plans.
//!
//! Facts the tests lean on:
//!
//! - The fixture has seven PRDs without front matter (`fixture-bare`,
//!   `-custom`, `-direct`, `-open`, `-shipped`, `-superseded`, `-watch`) and
//!   one with (`fixture-framed`).
//! - Reading a view may write derived statuses back into node files, so a test
//!   that goes on to undo never reads a view in between: it would change the
//!   bytes undo compares against.
//! - The undo store is `<state_dir>/backfills/<id>/manifest.json` plus
//!   `files/<n>` for entry `n`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use common::{copy_fixture, job, pr_facts, pr_url, print, FakeSources, JobFactsExt};
use lambert_core::backfill::{apply, apply_with_seam, propose, undo, BackfillError, Overrides};
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::links::LinkedVia;
use lambert_core::schema::Status;
use lambert_core::sources::{DocPrint, JobState, PrStatus};
use lambert_core::validate::{split, Split};
use lambert_core::write::sha256_hex;
use serde_json::{json, Map, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

const BY_APPLY: &str = "operator-apply";
const BY_UNDO: &str = "operator-undo";

/// Every PRD without front matter in the fixture.
const BARE: [&str; 7] = [
    "fixture-bare",
    "fixture-custom",
    "fixture-direct",
    "fixture-open",
    "fixture-shipped",
    "fixture-superseded",
    "fixture-watch",
];

/// The key order of a written block, only keys that have values.
const KEY_ORDER: [&str; 14] = [
    "node_id",
    "title",
    "grain",
    "status",
    "parent_id",
    "blocked_on",
    "blocked_reason",
    "superseded_by",
    "framer_mode",
    "priority",
    "tags",
    "plan_docs",
    "created",
    "updated",
];

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 23, 3, 0, 0).unwrap()
}

fn later() -> DateTime<Utc> {
    now() + chrono::Duration::hours(1)
}

/// The five fixture plans as the host would fingerprint them.
fn base(root: &Path) -> FakeSources {
    let mut sources = FakeSources::new();
    for (rel, seed, heading) in [
        (
            ".claude/plans/fixture-shipped-slice.md",
            "shipped-slice",
            "Fixture shipped slice",
        ),
        (
            ".claude/plans/fixture-unrelated.md",
            "unrelated",
            "Fixture unrelated plan",
        ),
        (
            ".claude/plans/fixture-watch-index.md",
            "watch-index",
            "Fixture watch index plan",
        ),
        (
            ".claude/plans/fixture-watch-second.md",
            "watch-second",
            "Fixture watch second index",
        ),
        (
            ".claude/plans/fixture-watch-slice.md",
            "watch-slice",
            "Fixture watch slice",
        ),
    ] {
        sources = sources.with_doc(root.join(rel), print(seed, Some(heading), &[]));
    }
    sources
}

fn plan_of(seed: &str) -> DocPrint {
    print(seed, None, &[])
}

fn shipped_url() -> String {
    pr_url("alpha/one", 1)
}

/// `base` plus a succeeded job whose plan is the shipped slice and whose PR
/// is merged: `fixture-shipped` proposes `done`.
fn shipped_sources(root: &Path) -> FakeSources {
    let u = shipped_url();
    base(root)
        .with_job(
            job("shipped")
                .state(JobState::Succeeded)
                .pr_url(&u)
                .plan(plan_of("shipped-slice")),
        )
        .with_pr(pr_facts(&u, PrStatus::Merged))
}

struct Rig {
    dir: TempDir,
    state: TempDir,
    engine: Engine,
}

impl Rig {
    fn new() -> Self {
        let dir = copy_fixture("backfill");
        let state = tempfile::tempdir().unwrap();
        let engine = Engine::open(EngineConfig {
            root: dir.path().to_path_buf(),
            state_dir: state.path().to_path_buf(),
            clock: Arc::new(FixedClock(now())),
            settings: LambertSettings::default(),
        })
        .expect("the engine opens");
        Rig { dir, state, engine }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn sources(&self) -> FakeSources {
        base(self.root())
    }

    fn store_dir(&self) -> PathBuf {
        self.state.path().join("backfills")
    }

    fn prd(&self, stem: &str) -> PathBuf {
        let docs = self.root().join("docs/prds").join(format!("{stem}.md"));
        if docs.exists() {
            docs
        } else {
            self.root().join(".claude/prds").join(format!("{stem}.md"))
        }
    }

    /// Every PRD file's bytes, by file stem.
    fn originals(&self) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        for dir in ["docs/prds", ".claude/prds"] {
            for entry in fs::read_dir(self.root().join(dir)).unwrap() {
                let path = entry.unwrap().path();
                out.insert(stem_of(&path.to_string_lossy()), fs::read(&path).unwrap());
            }
        }
        out
    }

    /// What `propose` says now, on a fresh view.
    fn propose(&self, sources: &FakeSources, phrases: &[&str]) -> Value {
        let view = self.engine.read_view(sources).expect("a read view");
        let phrases: Vec<String> = phrases.iter().map(|p| p.to_string()).collect();
        serde_json::to_value(propose(&view, sources, self.root(), &phrases)).unwrap()
    }

    fn apply_with(
        &self,
        sources: &FakeSources,
        overrides: &Overrides,
        phrases: &[&str],
    ) -> Result<Value, BackfillError> {
        let phrases: Vec<String> = phrases.iter().map(|p| p.to_string()).collect();
        apply(&self.engine, sources, overrides, &phrases, BY_APPLY, now())
            .map(|r| serde_json::to_value(&r).unwrap())
    }

    /// Apply with no overrides over the plain sources; the result as JSON.
    fn apply_plain(&self) -> Value {
        ok(self.apply_with(&self.sources(), &Overrides::new(), &[]))
    }

    fn undo(&self, id: &str) -> Result<Value, BackfillError> {
        undo(&self.engine, id, BY_UNDO, later()).map(|r| serde_json::to_value(&r).unwrap())
    }

    fn history(&self, node_id: &str) -> Vec<(String, String)> {
        self.engine
            .history()
            .recent(node_id, 100)
            .unwrap()
            .into_iter()
            .map(|e| (e.by, e.change))
            .collect()
    }

    /// How many history entries of `node_id` have exactly this change text.
    fn history_count(&self, node_id: &str, change: &str) -> Vec<String> {
        self.history(node_id)
            .into_iter()
            .filter(|(_, c)| c == change)
            .map(|(by, _)| by)
            .collect()
    }
}

fn ok<T>(r: Result<T, BackfillError>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => panic!("expected success, got {}: {}", e.code, e.detail),
    }
}

fn err<T>(r: Result<T, BackfillError>) -> BackfillError {
    match r {
        Ok(_) => panic!("expected an error, got success"),
        Err(e) => e,
    }
}

fn overrides(entries: &[(&str, Value)]) -> Overrides {
    let mut out = Overrides::new();
    for (node, fields) in entries {
        let map: Map<String, Value> = fields.as_object().expect("an object").clone();
        out.insert(node.to_string(), map);
    }
    out
}

fn stem_of(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// The `path` of every entry in `result[key]`.
fn paths(result: &Value, key: &str) -> Vec<String> {
    result[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} is an array: {result:#}"))
        .iter()
        .map(|e| match e {
            Value::String(s) => s.clone(),
            other => other["path"].as_str().unwrap().to_string(),
        })
        .collect()
}

fn stems(result: &Value, key: &str) -> BTreeSet<String> {
    paths(result, key).iter().map(|p| stem_of(p)).collect()
}

fn backfill_id(result: &Value) -> String {
    result["backfill_id"]
        .as_str()
        .unwrap_or_else(|| panic!("a backfill_id: {result:#}"))
        .to_string()
}

fn stem_set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

/// The front-matter YAML text and the bytes after the closing fence.
fn block_of(bytes: &[u8]) -> (String, Vec<u8>) {
    assert!(bytes.starts_with(b"---\n"), "the file opens with a fence");
    match split(bytes) {
        Split::Block {
            fm_start,
            fm_end,
            body_start,
        } => (
            String::from_utf8(bytes[fm_start..fm_end].to_vec()).unwrap(),
            bytes[body_start..].to_vec(),
        ),
        other => panic!("no front-matter block: {other:?}"),
    }
}

/// Empty lists carry no value: drop them so "absent" and "empty" compare equal.
fn without_empty_lists(value: &Value) -> Value {
    let mut map = value.as_object().expect("a mapping").clone();
    map.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
    Value::Object(map)
}

fn yaml_value(yaml: &str) -> Value {
    serde_yaml::from_str(yaml).expect("the block is valid YAML")
}

/// The unindented `key:` lines of a block, in order.
fn top_level_keys(yaml: &str) -> Vec<String> {
    yaml.lines()
        .filter(|l| !l.starts_with(|c: char| c.is_whitespace() || c == '-' || c == '#'))
        .filter_map(|l| l.split_once(':').map(|(k, _)| k.to_string()))
        .collect()
}

fn is_hex4(s: &str) -> bool {
    s.len() == 4 && s.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

/// `bf-<yyyymmddThhmmssZ>-<4 lowercase hex>`.
fn is_backfill_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("bf-") else {
        return false;
    };
    let Some((stamp, suffix)) = rest.split_once('-') else {
        return false;
    };
    let digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    stamp.len() == 16
        && digits(&stamp[..8])
        && &stamp[8..9] == "T"
        && digits(&stamp[9..15])
        && &stamp[15..] == "Z"
        && is_hex4(suffix)
}

fn append(path: impl AsRef<Path>, text: &str) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

/// Whether `<state>/backfills` holds no store.
fn no_store(rig: &Rig) -> bool {
    match fs::read_dir(rig.store_dir()) {
        Err(_) => true,
        Ok(mut entries) => entries.next().is_none(),
    }
}

fn store_ids(rig: &Rig) -> Vec<String> {
    match fs::read_dir(rig.store_dir()) {
        Err(_) => Vec::new(),
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
    }
}

fn manifest(store: &Path) -> Value {
    let text = fs::read_to_string(store.join("manifest.json")).expect("a manifest exists");
    serde_json::from_str(&text).expect("the manifest is JSON")
}

/// Problems with the undo store under `<state>/backfills`, given the original
/// bytes (by stem) of the files it must cover. Empty when the store is a
/// complete, correct copy of those files and nothing is recorded as written.
fn store_problems(state: &Path, expected: &BTreeMap<String, Vec<u8>>) -> Vec<String> {
    let mut problems = Vec::new();
    let ids: Vec<PathBuf> = match fs::read_dir(state.join("backfills")) {
        Ok(entries) => entries.map(|e| e.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    };
    if ids.len() != 1 {
        return vec![format!("expected one store, found {ids:?}")];
    }
    let store = &ids[0];
    let Ok(text) = fs::read_to_string(store.join("manifest.json")) else {
        return vec!["no manifest.json".to_string()];
    };
    let manifest: Value = serde_json::from_str(&text).unwrap();
    let entries = manifest["entries"].as_array().cloned().unwrap_or_default();
    let listed: BTreeSet<String> = entries
        .iter()
        .map(|e| stem_of(e["path"].as_str().unwrap_or("")))
        .collect();
    let wanted: BTreeSet<String> = expected.keys().cloned().collect();
    if listed != wanted || entries.len() != expected.len() {
        problems.push(format!("manifest lists {listed:?}, wanted {wanted:?}"));
    }
    for (n, entry) in entries.iter().enumerate() {
        let stem = stem_of(entry["path"].as_str().unwrap_or(""));
        let Some(original) = expected.get(&stem) else {
            continue;
        };
        if entry["node_id"] != json!(stem) {
            problems.push(format!("entry {n}: node_id is {}", entry["node_id"]));
        }
        if entry["original_sha256"] != json!(sha256_hex(original)) {
            problems.push(format!("entry {n} ({stem}): wrong original_sha256"));
        }
        if !entry["written_sha256"].is_null() {
            problems.push(format!("entry {n} ({stem}): written_sha256 is set early"));
        }
        match fs::read(store.join("files").join(n.to_string())) {
            Ok(copy) if &copy == original => {}
            Ok(_) => problems.push(format!("entry {n} ({stem}): files/{n} differs")),
            Err(e) => problems.push(format!("entry {n} ({stem}): files/{n} unreadable: {e}")),
        }
    }
    problems
}

// ---------------------------------------------------------------------------
// L8b-1: apply writes exactly the proposals plus overrides
// ---------------------------------------------------------------------------

#[test]
fn apply_writes_each_proposal_as_a_front_matter_block_ahead_of_the_untouched_original_bytes() {
    let rig = Rig::new();
    let originals = rig.originals();
    let proposed = rig.propose(&rig.sources(), &[]);

    let result = rig.apply_plain();

    assert_eq!(stems(&result, "written"), stem_set(&BARE), "{result:#}");
    assert!(
        result["failed"].as_array().unwrap().is_empty(),
        "{result:#}"
    );
    assert!(
        result["warnings"].as_array().unwrap().is_empty(),
        "every written file is a valid node: {result:#}"
    );
    for p in proposed["proposals"].as_array().unwrap() {
        let path = p["path"].as_str().unwrap();
        let stem = stem_of(path);
        let written = result["written"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["path"] == p["path"])
            .unwrap_or_else(|| panic!("{stem} was not written: {result:#}"));
        assert_eq!(written["node_id"], json!(stem));

        let now_bytes = fs::read(path).unwrap();
        let (yaml, body) = block_of(&now_bytes);
        assert_eq!(
            without_empty_lists(&yaml_value(&yaml)),
            without_empty_lists(&p["front_matter"]),
            "{stem}: the block is the proposal"
        );
        assert_eq!(body, originals[&stem], "{stem}: the original bytes follow");
    }
}

#[test]
fn apply_leaves_a_file_that_already_has_front_matter_untouched_and_reports_it_skipped() {
    let rig = Rig::new();
    let originals = rig.originals();
    let proposed = rig.propose(&rig.sources(), &[]);

    let result = rig.apply_plain();

    assert_eq!(result["skipped"], proposed["skipped"], "{result:#}");
    let skipped = result["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1);
    assert!(skipped[0]["path"]
        .as_str()
        .unwrap()
        .ends_with("/docs/prds/fixture-framed.md"));
    assert_eq!(skipped[0]["reason"], "already_has_front_matter");
    assert_eq!(
        fs::read(rig.prd("fixture-framed")).unwrap(),
        originals["fixture-framed"]
    );
}

#[test]
fn after_apply_propose_has_nothing_left_to_propose_for_the_files_written() {
    let rig = Rig::new();
    let result = rig.apply_plain();

    let again = rig.propose(&rig.sources(), &[]);

    let written = paths(&result, "written");
    for p in again["proposals"].as_array().unwrap() {
        assert!(
            !written.contains(&p["path"].as_str().unwrap().to_string()),
            "a written file is proposed again: {p:#}"
        );
    }
    assert!(
        again["proposals"].as_array().unwrap().is_empty(),
        "{again:#}"
    );
}

#[test]
fn a_second_apply_right_after_the_first_writes_nothing_and_makes_no_store() {
    let rig = Rig::new();
    let first = rig.apply_plain();
    let stores = store_ids(&rig);
    assert_eq!(stores, vec![backfill_id(&first)]);
    let after_first = rig.originals();

    let second = rig.apply_plain();

    assert!(
        second["written"].as_array().unwrap().is_empty(),
        "{second:#}"
    );
    assert!(
        second["failed"].as_array().unwrap().is_empty(),
        "{second:#}"
    );
    assert!(second["backfill_id"].is_null(), "{second:#}");
    assert_eq!(store_ids(&rig), stores, "no new store directory");
    assert_eq!(rig.originals(), after_first, "no file changed");
}

#[test]
fn the_backfill_id_has_the_documented_shape_and_carries_the_time_given() {
    let rig = Rig::new();

    let result = rig.apply_plain();

    let id = backfill_id(&result);
    assert!(is_backfill_id(&id), "bad id {id:?}");
    assert!(
        id.starts_with("bf-20261223T030000Z-"),
        "the id carries the UTC instant given: {id}"
    );
    assert!(
        rig.store_dir().join(&id).join("manifest.json").is_file(),
        "the store is named by the id"
    );
}

#[test]
fn overrides_replace_proposed_values_in_the_file_and_leave_other_files_as_proposed() {
    let rig = Rig::new();
    let proposed = rig.propose(&rig.sources(), &[]);
    let fields = json!({
        "title": "Overridden title",
        "status": "ready",
        "priority": "high",
        "tags": ["alpha", "beta-two"],
        "created": "2026-11-01",
        "updated": "2026-11-02",
        "framer_mode": "stop_and_ask"
    });

    let result = ok(rig.apply_with(
        &rig.sources(),
        &overrides(&[("fixture-direct", fields.clone())]),
        &[],
    ));

    assert_eq!(stems(&result, "written"), stem_set(&BARE), "{result:#}");
    for p in proposed["proposals"].as_array().unwrap() {
        let path = p["path"].as_str().unwrap();
        let stem = stem_of(path);
        let (yaml, _) = block_of(&fs::read(path).unwrap());
        let mut expected = p["front_matter"].as_object().unwrap().clone();
        if stem == "fixture-direct" {
            for (k, v) in fields.as_object().unwrap() {
                expected.insert(k.clone(), v.clone());
            }
        }
        assert_eq!(
            without_empty_lists(&yaml_value(&yaml)),
            without_empty_lists(&Value::Object(expected)),
            "{stem}"
        );
    }
    let (yaml, _) = block_of(&fs::read(rig.prd("fixture-direct")).unwrap());
    assert_eq!(yaml_value(&yaml)["title"], "Overridden title");
    assert_eq!(yaml_value(&yaml)["priority"], "high");
}

#[test]
fn blocks_list_their_keys_in_the_documented_order_and_only_keys_that_have_values() {
    let rig = Rig::new();
    let proposed = rig.propose(&rig.sources(), &["until the reviewer signs off"]);
    let extras = json!({
        "priority": "low",
        "tags": ["ordered"],
        "framer_mode": "pick_and_record"
    });
    let overrides = overrides(&[
        ("fixture-direct", extras.clone()),
        ("fixture-open", extras.clone()),
        ("fixture-superseded", extras),
    ]);

    ok(rig.apply_with(
        &rig.sources(),
        &overrides,
        &["until the reviewer signs off"],
    ));

    for p in proposed["proposals"].as_array().unwrap() {
        let path = p["path"].as_str().unwrap();
        let stem = stem_of(path);
        let (yaml, _) = block_of(&fs::read(path).unwrap());

        let keys = top_level_keys(&yaml);
        let positions: Vec<usize> = keys
            .iter()
            .map(|k| {
                KEY_ORDER
                    .iter()
                    .position(|o| o == k)
                    .unwrap_or_else(|| panic!("{stem}: unexpected key {k}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|w| w[0] < w[1]),
            "{stem}: keys out of order: {keys:?}"
        );
        assert_eq!(
            keys[..5],
            ["node_id", "title", "grain", "status", "parent_id"],
            "{stem}"
        );
        let parsed = yaml_value(&yaml);
        assert!(
            parsed["parent_id"].is_null(),
            "{stem}: roots carry parent_id: null"
        );
        assert!(
            keys.contains(&"parent_id".to_string()),
            "{stem}: parent_id is always written"
        );
        for key in ["blocked_on", "blocked_reason", "superseded_by"] {
            let has_value =
                !p["front_matter"][key].is_null() && p["front_matter"][key] != json!([]);
            assert_eq!(
                keys.contains(&key.to_string()),
                has_value,
                "{stem}: {key} is written only when it has a value"
            );
        }
        for key in ["priority", "tags", "framer_mode"] {
            assert_eq!(
                keys.contains(&key.to_string()),
                ["fixture-direct", "fixture-open", "fixture-superseded"].contains(&stem.as_str()),
                "{stem}: {key} appears only where an override gave it"
            );
        }
    }
}

#[test]
fn apply_honours_the_open_phrases_the_host_supplies() {
    let rig = Rig::new();
    let phrases = ["until the reviewer signs off"];
    let proposed = rig.propose(&rig.sources(), &phrases);

    ok(rig.apply_with(&rig.sources(), &Overrides::new(), &phrases));

    let (yaml, _) = block_of(&fs::read(rig.prd("fixture-custom")).unwrap());
    let written = yaml_value(&yaml);
    assert_eq!(written["status"], "blocked");
    assert_eq!(written["blocked_on"], json!(["operator"]));
    let p = proposed["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["path"].as_str().unwrap().ends_with("fixture-custom.md"))
        .unwrap();
    assert_eq!(written["status"], p["front_matter"]["status"]);
}

// ---------------------------------------------------------------------------
// L8b-2: bad overrides write nothing
// ---------------------------------------------------------------------------

fn assert_rejected_without_a_trace(rig: &Rig, overrides: &Overrides, what: &str) {
    let before = rig.originals();

    let e = err(rig.apply_with(&rig.sources(), overrides, &[]));

    assert_eq!(e.code, "invalid_args", "{what}: {}", e.detail);
    assert_eq!(rig.originals(), before, "{what}: no file changed");
    assert!(no_store(rig), "{what}: no undo store was made");
}

#[test]
fn an_override_for_an_unknown_node_id_is_rejected_and_nothing_is_written() {
    let rig = Rig::new();
    assert_rejected_without_a_trace(
        &rig,
        &overrides(&[("fixture-no-such-node", json!({"title": "x"}))]),
        "unknown node",
    );
}

#[test]
fn an_override_of_an_unknown_field_is_rejected_and_nothing_is_written() {
    let rig = Rig::new();
    assert_rejected_without_a_trace(
        &rig,
        &overrides(&[("fixture-direct", json!({"colour": "red"}))]),
        "unknown field",
    );
}

#[test]
fn an_override_with_an_invalid_value_is_rejected_and_nothing_is_written() {
    let rig = Rig::new();
    for (field, value) in [
        ("status", json!("nonsense")),
        ("created", json!("not-a-date")),
        ("tags", json!("x")),
        ("priority", json!("urgent")),
        ("framer_mode", json!("shout")),
        ("title", json!(5)),
    ] {
        assert_rejected_without_a_trace(
            &rig,
            &overrides(&[("fixture-direct", json!({ field: value.clone() }))]),
            &format!("{field}: {value}"),
        );
    }
}

#[test]
fn one_bad_override_among_good_ones_stops_the_whole_apply() {
    let rig = Rig::new();
    assert_rejected_without_a_trace(
        &rig,
        &overrides(&[
            ("fixture-direct", json!({"title": "Fine"})),
            ("fixture-open", json!({"status": "nonsense"})),
        ]),
        "good and bad together",
    );
}

// ---------------------------------------------------------------------------
// L8b-3: undo restores exact prior bytes
// ---------------------------------------------------------------------------

#[test]
fn undo_restores_the_exact_prior_bytes_of_every_written_file() {
    let rig = Rig::new();
    let originals = rig.originals();
    let applied = rig.apply_plain();
    assert_ne!(rig.originals(), originals, "apply changed the files");

    let undone = ok(rig.undo(&backfill_id(&applied)));

    assert_eq!(undone["backfill_id"], applied["backfill_id"]);
    assert_eq!(stems(&undone, "restored"), stem_set(&BARE), "{undone:#}");
    assert!(undone["already_restored"].as_array().unwrap().is_empty());
    assert!(undone["left_alone"].as_array().unwrap().is_empty());
    assert_eq!(
        rig.originals(),
        originals,
        "every file is byte-identical again"
    );
}

#[cfg(unix)]
#[test]
fn undo_keeps_the_file_permissions_the_file_had_before_apply() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new();
    let path = rig.prd("fixture-direct");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let applied = rig.apply_plain();

    ok(rig.undo(&backfill_id(&applied)));

    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o640);
}

#[test]
fn undo_leaves_a_file_edited_since_apply_alone_and_still_restores_the_others() {
    let rig = Rig::new();
    let originals = rig.originals();
    let applied = rig.apply_plain();
    let edited = rig.prd("fixture-open");
    append(&edited, "\nAn edit made after the backfill.\n");
    let edited_bytes = fs::read(&edited).unwrap();

    let undone = ok(rig.undo(&backfill_id(&applied)));

    let left = undone["left_alone"].as_array().unwrap();
    assert_eq!(left.len(), 1, "{undone:#}");
    assert!(left[0]["path"]
        .as_str()
        .unwrap()
        .ends_with("fixture-open.md"));
    assert_eq!(left[0]["reason"], "changed_since_apply");
    assert_eq!(
        stems(&undone, "restored"),
        stem_set(&BARE)
            .difference(&stem_set(&["fixture-open"]))
            .cloned()
            .collect()
    );
    assert_eq!(fs::read(&edited).unwrap(), edited_bytes, "the edit stays");
    for (stem, bytes) in &originals {
        if stem != "fixture-open" {
            assert_eq!(&rig.originals()[stem], bytes, "{stem} is restored");
        }
    }
}

#[test]
fn undo_leaves_a_file_deleted_since_apply_alone() {
    let rig = Rig::new();
    let applied = rig.apply_plain();
    fs::remove_file(rig.prd("fixture-watch")).unwrap();

    let undone = ok(rig.undo(&backfill_id(&applied)));

    let left = undone["left_alone"].as_array().unwrap();
    assert_eq!(left.len(), 1, "{undone:#}");
    assert!(left[0]["path"]
        .as_str()
        .unwrap()
        .ends_with("fixture-watch.md"));
    assert_eq!(left[0]["reason"], "changed_since_apply");
    assert_eq!(undone["restored"].as_array().unwrap().len(), BARE.len() - 1);
}

#[test]
fn a_second_undo_reports_every_file_as_already_restored() {
    let rig = Rig::new();
    let originals = rig.originals();
    let applied = rig.apply_plain();
    let id = backfill_id(&applied);
    ok(rig.undo(&id));

    let again = ok(rig.undo(&id));

    assert!(
        again["restored"].as_array().unwrap().is_empty(),
        "{again:#}"
    );
    assert!(
        again["left_alone"].as_array().unwrap().is_empty(),
        "{again:#}"
    );
    assert_eq!(stems(&again, "already_restored"), stem_set(&BARE));
    assert_eq!(rig.originals(), originals);
}

#[test]
fn undo_of_an_unknown_backfill_id_is_not_found() {
    let rig = Rig::new();
    rig.apply_plain();

    for id in ["bf-20200101T000000Z-0000", "../x", "..", "nonsense"] {
        let e = err(rig.undo(id));
        assert_eq!(e.code, "not_found", "{id}: {}", e.detail);
    }
}

// ---------------------------------------------------------------------------
// L8b-4: the undo store exists before any file is touched
// ---------------------------------------------------------------------------

#[test]
fn the_undo_store_is_complete_before_the_first_file_is_written() {
    let rig = Rig::new();
    let originals = rig.originals();
    let proposed = rig.propose(&rig.sources(), &[]);
    let will_write: BTreeMap<String, Vec<u8>> = proposed["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| stem_of(p["path"].as_str().unwrap()))
        .map(|stem| (stem.clone(), originals[&stem].clone()))
        .collect();
    assert_eq!(will_write.len(), BARE.len());

    let mut calls: Vec<String> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let result = {
        let state = rig.state.path().to_path_buf();
        let phrases: Vec<String> = Vec::new();
        ok(apply_with_seam(
            &rig.engine,
            &rig.sources(),
            &Overrides::new(),
            &phrases,
            BY_APPLY,
            now(),
            &mut |path: &Path| {
                let stem = stem_of(&path.to_string_lossy());
                if calls.is_empty() {
                    problems.extend(store_problems(&state, &will_write));
                }
                if fs::read(path).ok().as_ref() != originals.get(&stem) {
                    problems.push(format!("{stem}: touched before its own write"));
                }
                calls.push(stem);
            },
        ))
    };
    let result = serde_json::to_value(&result).unwrap();

    assert!(problems.is_empty(), "{problems:#?}");
    assert_eq!(
        calls.iter().cloned().collect::<BTreeSet<_>>(),
        stem_set(&BARE),
        "the seam fires once per file"
    );
    assert_eq!(calls.len(), BARE.len());

    // Afterwards the manifest records what was written.
    let store = rig.store_dir().join(backfill_id(&result));
    let m = manifest(&store);
    for entry in m["entries"].as_array().unwrap() {
        let path = entry["path"].as_str().unwrap();
        assert_eq!(
            entry["written_sha256"],
            json!(sha256_hex(&fs::read(path).unwrap())),
            "{path}: written_sha256 is the hash of the new bytes"
        );
    }
}

#[test]
fn a_file_whose_write_fails_is_reported_failed_and_the_others_still_land() {
    let rig = Rig::new();
    let originals = rig.originals();
    let proposed = rig.propose(&rig.sources(), &[]);
    let will_write: BTreeMap<String, Vec<u8>> = proposed["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| stem_of(p["path"].as_str().unwrap()))
        .map(|stem| (stem.clone(), originals[&stem].clone()))
        .collect();

    let mut failing: Option<PathBuf> = None;
    let mut early_problems: Vec<String> = Vec::new();
    let state = rig.state.path().to_path_buf();
    let phrases: Vec<String> = Vec::new();
    let result = ok(apply_with_seam(
        &rig.engine,
        &rig.sources(),
        &Overrides::new(),
        &phrases,
        BY_APPLY,
        now(),
        &mut |path: &Path| {
            if failing.is_none() {
                early_problems.extend(store_problems(&state, &will_write));
                append(path, "\nEdited while the backfill ran.\n");
                failing = Some(path.to_path_buf());
            }
        },
    ));
    let result = serde_json::to_value(&result).unwrap();
    let failing = failing.expect("the seam fired");
    let failing_stem = stem_of(&failing.to_string_lossy());

    assert!(early_problems.is_empty(), "{early_problems:#?}");
    let failed = result["failed"].as_array().unwrap();
    assert_eq!(failed.len(), 1, "{result:#}");
    assert_eq!(stem_of(failed[0]["path"].as_str().unwrap()), failing_stem);
    assert!(!failed[0]["error"].as_str().unwrap_or("").is_empty());
    assert_eq!(
        stems(&result, "written"),
        stem_set(&BARE)
            .difference(&stem_set(&[failing_stem.as_str()]))
            .cloned()
            .collect(),
        "{result:#}"
    );

    // The manifest is complete and only the written files carry a new hash.
    let m = manifest(&rig.store_dir().join(backfill_id(&result)));
    let entries = m["entries"].as_array().unwrap();
    assert_eq!(entries.len(), BARE.len());
    for entry in entries {
        let stem = stem_of(entry["path"].as_str().unwrap());
        if stem == failing_stem {
            assert!(
                entry["written_sha256"].is_null(),
                "the failed file was never written"
            );
        } else {
            assert!(entry["written_sha256"].is_string(), "{stem} was written");
        }
    }

    // Undo restores what landed and leaves the failed file's edit in place.
    let edited_bytes = fs::read(&failing).unwrap();
    let undone = ok(rig.undo(&backfill_id(&result)));
    assert_eq!(
        stems(&undone, "restored"),
        stems(&result, "written"),
        "{undone:#}"
    );
    assert!(undone["already_restored"].as_array().unwrap().is_empty());
    let left = undone["left_alone"].as_array().unwrap();
    assert_eq!(left.len(), 1, "{undone:#}");
    assert_eq!(stem_of(left[0]["path"].as_str().unwrap()), failing_stem);
    assert_eq!(left[0]["reason"], "changed_since_apply");
    assert_eq!(fs::read(&failing).unwrap(), edited_bytes);
    for (stem, bytes) in &originals {
        if *stem != failing_stem {
            assert_eq!(&rig.originals()[stem], bytes, "{stem} is back as it was");
        }
    }
}

// ---------------------------------------------------------------------------
// L8b-5: the links show up in the very next view
// ---------------------------------------------------------------------------

#[test]
fn right_after_apply_a_shipped_prd_shows_its_job_and_merged_pr_and_is_done() {
    let rig = Rig::new();
    let u = shipped_url();
    let result = ok(rig.apply_with(&shipped_sources(rig.root()), &Overrides::new(), &[]));
    assert!(
        stems(&result, "written").contains("fixture-shipped"),
        "{result:#}"
    );

    let view = rig
        .engine
        .read_view(&shipped_sources(rig.root()))
        .expect("a read view");

    let links = view
        .links()
        .node("fixture-shipped")
        .expect("the node has links");
    let linked_job = links
        .jobs
        .iter()
        .find(|j| j.id == "shipped")
        .unwrap_or_else(|| panic!("the job is linked: {links:#?}"));
    assert_eq!(linked_job.linked_via, LinkedVia::PlanDoc);
    let linked_pr = links
        .prs
        .iter()
        .find(|p| p.url == u)
        .unwrap_or_else(|| panic!("the PR is linked: {links:#?}"));
    assert_eq!(linked_pr.linked_via, LinkedVia::MotherJob);
    assert_eq!(linked_pr.status, PrStatus::Merged);
    assert_eq!(
        view.computed().node("fixture-shipped").unwrap().status,
        Status::Done
    );
}

// ---------------------------------------------------------------------------
// L8b-6: history
// ---------------------------------------------------------------------------

#[test]
fn apply_logs_one_backfilled_entry_per_written_file_under_the_given_writer() {
    let rig = Rig::new();

    let result = rig.apply_plain();

    let id = backfill_id(&result);
    let change = format!("backfilled ({id})");
    for stem in BARE {
        assert_eq!(
            rig.history_count(stem, &change),
            vec![BY_APPLY.to_string()],
            "{stem}"
        );
    }
    assert!(
        rig.history_count("fixture-framed", &change).is_empty(),
        "a skipped file is not logged"
    );
}

#[test]
fn undo_logs_one_entry_per_restored_file_and_none_for_the_files_it_did_not_restore() {
    let rig = Rig::new();
    let applied = rig.apply_plain();
    let id = backfill_id(&applied);
    append(rig.prd("fixture-open"), "\nEdited after the backfill.\n");

    let undone = ok(rig.undo(&id));

    let change = format!("backfill undone ({id})");
    assert_eq!(undone["left_alone"].as_array().unwrap().len(), 1);
    for stem in BARE {
        let expected = if stem == "fixture-open" {
            Vec::new()
        } else {
            vec![BY_UNDO.to_string()]
        };
        assert_eq!(rig.history_count(stem, &change), expected, "{stem}");
    }

    // A second undo has nothing to restore, so it logs nothing more.
    ok(rig.undo(&id));
    for stem in BARE.iter().filter(|s| **s != "fixture-open") {
        assert_eq!(rig.history_count(stem, &change).len(), 1, "{stem}");
    }
}
