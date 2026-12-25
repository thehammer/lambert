//! The `lambert.backfill` operation rules (L8c), stated as tests: the tool
//! reached through `ops::call` proposes with no arguments, applies with
//! `apply: true` (plus overrides) and undoes with `undo: "<backfill_id>"`, and
//! it refuses malformed calls without writing anything.
//!
//! The rig is the one of `backfill_apply.rs`: a temp copy of the `backfill`
//! fixture, a separate temp state dir, a `FixedClock` and a scripted
//! `FakeSources` that fingerprints the five fixture plans. The calls go through
//! `ops::call` only; the propose rules themselves live in `backfill_propose.rs`
//! and the apply/undo rules in `backfill_apply.rs`.
//!
//! Facts the tests lean on:
//!
//! - The fixture has seven PRDs without front matter (`fixture-bare`,
//!   `-custom`, `-direct`, `-open`, `-shipped`, `-superseded`, `-watch`) and
//!   one with (`fixture-framed`).
//! - `fixture-custom` proposes `framing` unless the caller supplies the phrase
//!   `until the reviewer signs off`, which makes it `blocked`.
//! - Reading a view may write derived statuses back into node files, so a test
//!   that goes on to undo never reads a view between apply and undo.
//! - The undo store is `<state_dir>/backfills/<id>/`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, TimeZone, Utc};
use common::{copy_fixture, print, FakeSources};
use lambert_core::backfill::propose;
use lambert_core::clock::FixedClock;
use lambert_core::config::LambertSettings;
use lambert_core::engine::{Engine, EngineConfig};
use lambert_core::ops::{call, is_write, OpContext, ToolError};
use lambert_core::validate::{split, Split};
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

const BY: &str = "operator-tool";
const BY_UNDO: &str = "operator-undoer";
const PHRASE: &str = "until the reviewer signs off";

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

    fn prd_files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for dir in ["docs/prds", ".claude/prds"] {
            for entry in fs::read_dir(self.root().join(dir)).unwrap() {
                out.push(entry.unwrap().path());
            }
        }
        out
    }

    /// Every PRD file's bytes, by file stem.
    fn bytes(&self) -> BTreeMap<String, Vec<u8>> {
        self.prd_files()
            .into_iter()
            .map(|p| (stem_of(&p.to_string_lossy()), fs::read(&p).unwrap()))
            .collect()
    }

    /// Every PRD file's bytes and modification time, by file stem.
    fn snapshot(&self) -> BTreeMap<String, (Vec<u8>, SystemTime)> {
        self.prd_files()
            .into_iter()
            .map(|p| {
                let mtime = fs::metadata(&p).unwrap().modified().unwrap();
                (
                    stem_of(&p.to_string_lossy()),
                    (fs::read(&p).unwrap(), mtime),
                )
            })
            .collect()
    }

    /// Whether `<state>/backfills` holds no store.
    fn no_store(&self) -> bool {
        match fs::read_dir(self.store_dir()) {
            Err(_) => true,
            Ok(mut entries) => entries.next().is_none(),
        }
    }

    /// `ops::call("lambert.backfill", args)` as `by` at `at`.
    fn call_as(&self, args: Value, by: &str, at: DateTime<Utc>) -> Result<Value, ToolError> {
        call(
            &self.engine,
            &base(self.root()),
            "lambert.backfill",
            &args,
            OpContext { by, now: at },
        )
    }

    fn call(&self, args: Value) -> Result<Value, ToolError> {
        self.call_as(args, BY, now())
    }

    /// Apply with the given extra arguments merged over `{apply: true}`.
    fn apply(&self, extra: Value) -> Value {
        let mut args = json!({"apply": true});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        ok(self.call(args))
    }

    fn undo(&self, id: &str) -> Result<Value, ToolError> {
        self.call_as(json!({ "undo": id }), BY_UNDO, later())
    }

    /// The `by` of every history entry of `node_id` whose change names `id`.
    fn history_by(&self, node_id: &str, id: &str) -> Vec<String> {
        self.engine
            .history()
            .recent(node_id, 100)
            .unwrap()
            .into_iter()
            .filter(|e| e.change.contains(id))
            .map(|e| e.by)
            .collect()
    }
}

fn ok(r: Result<Value, ToolError>) -> Value {
    match r {
        Ok(v) => v,
        Err(e) => panic!("expected success, got {}: {}", e.code, e.detail),
    }
}

fn err(r: Result<Value, ToolError>) -> ToolError {
    match r {
        Ok(v) => panic!("expected an error, got success: {v:#}"),
        Err(e) => e,
    }
}

fn stem_of(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// The stem of the `path` of every entry in `result[key]`.
fn stems(result: &Value, key: &str) -> BTreeSet<String> {
    result[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} is an array: {result:#}"))
        .iter()
        .map(|e| match e {
            Value::String(s) => stem_of(s),
            other => stem_of(other["path"].as_str().unwrap()),
        })
        .collect()
}

fn stem_set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn backfill_id(result: &Value) -> String {
    result["backfill_id"]
        .as_str()
        .unwrap_or_else(|| panic!("a backfill_id: {result:#}"))
        .to_string()
}

/// The front-matter YAML of a file written by backfill.
fn front_matter(bytes: &[u8]) -> Value {
    match split(bytes) {
        Split::Block {
            fm_start, fm_end, ..
        } => serde_yaml::from_str(std::str::from_utf8(&bytes[fm_start..fm_end]).unwrap())
            .expect("the block is valid YAML"),
        other => panic!("no front-matter block: {other:?}"),
    }
}

/// The proposed `status` of one fixture file in a propose result.
fn proposed_status(result: &Value, stem: &str) -> String {
    result["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| stem_of(p["path"].as_str().unwrap()) == stem)
        .unwrap_or_else(|| panic!("{stem} has no proposal: {result:#}"))["front_matter"]["status"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Asserts `args` is refused as `invalid_args` and leaves no trace: every PRD
/// file keeps its bytes and the undo store is not created.
fn assert_refused_without_a_trace(rig: &Rig, args: Value) {
    let before = rig.bytes();

    let e = err(rig.call(args.clone()));

    assert_eq!(e.code, "invalid_args", "{args}: {}", e.detail);
    assert_eq!(rig.bytes(), before, "{args}: a file changed");
    assert!(
        !rig.store_dir().exists(),
        "{args}: the refusal made a backfills directory"
    );
}

// ---------------------------------------------------------------------------
// L8c-1: no arguments proposes and writes nothing
// ---------------------------------------------------------------------------

#[test]
fn with_no_arguments_the_tool_returns_the_propose_result_unchanged() {
    let rig = Rig::new();

    let result = ok(rig.call(json!({})));

    let sources = base(rig.root());
    let view = rig.engine.read_view(&sources).expect("a read view");
    let expected = serde_json::to_value(propose(&view, &sources, rig.root(), &[])).unwrap();
    assert_eq!(result, expected);
    assert_eq!(stems(&result, "proposals"), stem_set(&BARE), "{result:#}");
    assert!(result["summary"].is_object(), "{result:#}");
}

#[test]
fn proposing_writes_nothing_neither_bytes_nor_modification_times_of_any_prd() {
    let rig = Rig::new();
    let before = rig.snapshot();

    ok(rig.call(json!({})));

    assert_eq!(rig.snapshot(), before);
    assert!(!rig.store_dir().exists(), "no undo store is made");
}

#[test]
fn proposing_lists_the_file_that_already_has_front_matter_under_skipped() {
    let rig = Rig::new();

    let result = ok(rig.call(json!({})));

    let skipped = result["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1, "{result:#}");
    assert!(skipped[0]["path"]
        .as_str()
        .unwrap()
        .ends_with("/docs/prds/fixture-framed.md"));
    assert_eq!(skipped[0]["reason"], "already_has_front_matter");
    assert!(
        !stems(&result, "proposals").contains("fixture-framed"),
        "a file with front matter is not proposed"
    );
}

// ---------------------------------------------------------------------------
// L8c-2: apply (with overrides) and undo
// ---------------------------------------------------------------------------

#[test]
fn apply_true_writes_every_proposal_and_returns_a_backfill_id() {
    let rig = Rig::new();
    let before = rig.bytes();
    let proposed = ok(rig.call(json!({})));

    let result = rig.apply(json!({}));

    assert_eq!(stems(&result, "written"), stem_set(&BARE), "{result:#}");
    assert!(
        result["failed"].as_array().unwrap().is_empty(),
        "{result:#}"
    );
    assert!(
        result["warnings"].as_array().unwrap().is_empty(),
        "{result:#}"
    );
    assert_eq!(result["skipped"], proposed["skipped"], "{result:#}");
    let id = backfill_id(&result);
    assert!(
        rig.store_dir().join(&id).join("manifest.json").is_file(),
        "the undo store is named by the id"
    );
    let after = rig.bytes();
    for stem in BARE {
        let bytes = &after[stem];
        assert!(bytes.starts_with(b"---\n"), "{stem} opens with a block");
        assert!(
            bytes.ends_with(&before[stem]),
            "{stem}: original bytes stay"
        );
        assert_eq!(
            front_matter(bytes)["status"],
            json!(proposed_status(&proposed, stem)),
            "{stem}: the block is the proposal"
        );
    }
    assert_eq!(after["fixture-framed"], before["fixture-framed"]);
}

#[test]
fn apply_with_overrides_writes_the_overridden_values_and_leaves_other_files_as_proposed() {
    let rig = Rig::new();
    let proposed = ok(rig.call(json!({})));

    let result = rig.apply(json!({
        "overrides": {"fixture-direct": {"title": "Overridden title", "priority": "high"}}
    }));

    assert_eq!(stems(&result, "written"), stem_set(&BARE), "{result:#}");
    let direct = front_matter(&fs::read(rig.prd("fixture-direct")).unwrap());
    assert_eq!(direct["title"], "Overridden title");
    assert_eq!(direct["priority"], "high");
    let open = front_matter(&fs::read(rig.prd("fixture-open")).unwrap());
    assert_ne!(open["title"], "Overridden title");
    assert_eq!(
        open["status"],
        json!(proposed_status(&proposed, "fixture-open"))
    );
}

#[test]
fn undo_with_the_backfill_id_restores_the_exact_prior_bytes_of_every_written_file() {
    let rig = Rig::new();
    let before = rig.bytes();
    let applied = rig.apply(json!({
        "overrides": {"fixture-direct": {"title": "Overridden title"}}
    }));
    assert_ne!(rig.bytes(), before, "apply changed the files");

    let undone = ok(rig.undo(&backfill_id(&applied)));

    assert_eq!(undone["backfill_id"], applied["backfill_id"]);
    assert_eq!(stems(&undone, "restored"), stem_set(&BARE), "{undone:#}");
    assert!(undone["already_restored"].as_array().unwrap().is_empty());
    assert!(undone["left_alone"].as_array().unwrap().is_empty());
    assert_eq!(rig.bytes(), before, "every file is byte-identical again");
}

#[test]
fn undoing_a_second_time_reports_every_file_as_already_restored_and_changes_nothing() {
    let rig = Rig::new();
    let before = rig.bytes();
    let id = backfill_id(&rig.apply(json!({})));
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
    assert_eq!(rig.bytes(), before);
}

#[test]
fn apply_and_undo_record_the_caller_in_each_written_files_history() {
    let rig = Rig::new();
    let id = backfill_id(&rig.apply(json!({})));
    ok(rig.undo(&id));

    for stem in BARE {
        let by = rig.history_by(stem, &id);
        assert_eq!(
            by,
            vec![BY_UNDO.to_string(), BY.to_string()],
            "{stem}: undo then apply, each under the caller of that call"
        );
    }
    assert!(
        rig.history_by("fixture-framed", &id).is_empty(),
        "a skipped file is not logged"
    );
}

#[test]
fn undoing_an_unknown_backfill_id_is_not_found_and_leaves_every_file_as_applied() {
    let rig = Rig::new();
    rig.apply(json!({}));
    let applied = rig.bytes();
    let stores: Vec<_> = fs::read_dir(rig.store_dir()).unwrap().collect();

    let e = err(rig.undo("bf-unknown"));

    assert_eq!(e.code, "not_found", "{}", e.detail);
    assert_eq!(rig.bytes(), applied);
    assert_eq!(fs::read_dir(rig.store_dir()).unwrap().count(), stores.len());
}

#[test]
fn undoing_an_unknown_backfill_id_before_any_apply_is_not_found_and_makes_no_store() {
    let rig = Rig::new();
    let before = rig.bytes();

    let e = err(rig.undo("bf-unknown"));

    assert_eq!(e.code, "not_found", "{}", e.detail);
    assert_eq!(rig.bytes(), before);
    assert!(rig.no_store());
}

// ---------------------------------------------------------------------------
// L8c-3: refusals are invalid_args and write nothing
// ---------------------------------------------------------------------------

#[test]
fn apply_together_with_undo_is_refused_as_invalid_args_and_writes_nothing() {
    let rig = Rig::new();

    assert_refused_without_a_trace(&rig, json!({"apply": true, "undo": "x"}));
    assert_refused_without_a_trace(&rig, json!({"apply": true, "undo": "bf-unknown"}));
}

#[test]
fn an_unknown_key_is_refused_as_invalid_args_and_writes_nothing() {
    let rig = Rig::new();

    assert_refused_without_a_trace(&rig, json!({"nonsense": 1}));
    assert_refused_without_a_trace(&rig, json!({"apply": true, "nonsense": 1}));
    assert_refused_without_a_trace(&rig, json!({"undo": "bf-unknown", "nonsense": 1}));
}

#[test]
fn apply_false_with_overrides_is_refused_as_invalid_args_and_writes_nothing() {
    let rig = Rig::new();

    assert_refused_without_a_trace(
        &rig,
        json!({"apply": false, "overrides": {"fixture-direct": {"title": "Nope"}}}),
    );
    assert_refused_without_a_trace(
        &rig,
        json!({"overrides": {"fixture-direct": {"title": "Nope"}}}),
    );
}

#[test]
fn undo_with_overrides_or_open_phrases_is_refused_as_invalid_args_and_writes_nothing() {
    let rig = Rig::new();

    assert_refused_without_a_trace(&rig, json!({"undo": "bf-unknown", "overrides": {}}));
    assert_refused_without_a_trace(
        &rig,
        json!({"undo": "bf-unknown", "overrides": {"fixture-direct": {"title": "Nope"}}}),
    );
    assert_refused_without_a_trace(&rig, json!({"undo": "bf-unknown", "open_phrases": []}));
    assert_refused_without_a_trace(
        &rig,
        json!({"undo": "bf-unknown", "open_phrases": [PHRASE]}),
    );
}

#[test]
fn override_values_that_are_not_objects_are_refused_as_invalid_args_and_write_nothing() {
    let rig = Rig::new();

    for bad in [json!("Nope"), json!(5), json!(["title"]), json!(null)] {
        assert_refused_without_a_trace(
            &rig,
            json!({"apply": true, "overrides": {"fixture-direct": bad}}),
        );
    }
    assert_refused_without_a_trace(&rig, json!({"apply": true, "overrides": "fixture-direct"}));
}

#[test]
fn arguments_of_the_wrong_type_are_refused_as_invalid_args_and_write_nothing() {
    let rig = Rig::new();

    assert_refused_without_a_trace(&rig, json!({"apply": "yes"}));
    assert_refused_without_a_trace(&rig, json!({"undo": true}));
    assert_refused_without_a_trace(&rig, json!({"undo": 5}));
    assert_refused_without_a_trace(&rig, json!({"open_phrases": PHRASE}));
    assert_refused_without_a_trace(&rig, json!({"open_phrases": [5]}));
}

#[test]
fn an_arguments_value_that_is_not_an_object_is_refused_as_invalid_args() {
    let rig = Rig::new();

    for args in [json!(null), json!("apply"), json!([true])] {
        let e = err(rig.call(args.clone()));
        assert_eq!(e.code, "invalid_args", "{args}: {}", e.detail);
    }
    assert!(rig.no_store());
}

// ---------------------------------------------------------------------------
// L8c-4: write classification
// ---------------------------------------------------------------------------

#[test]
fn a_propose_call_is_not_a_write() {
    assert!(!is_write("lambert.backfill", &json!({})));
    assert!(!is_write(
        "lambert.backfill",
        &json!({"open_phrases": [PHRASE]})
    ));
}

#[test]
fn an_apply_call_is_a_write() {
    assert!(is_write("lambert.backfill", &json!({"apply": true})));
    assert!(is_write(
        "lambert.backfill",
        &json!({"apply": true, "overrides": {"fixture-direct": {"title": "T"}}})
    ));
}

#[test]
fn an_undo_call_is_a_write() {
    assert!(is_write("lambert.backfill", &json!({"undo": "bf-x"})));
}

// ---------------------------------------------------------------------------
// L8c-5: open_phrases
// ---------------------------------------------------------------------------

#[test]
fn without_open_phrases_the_custom_phrase_file_is_proposed_as_framing() {
    let rig = Rig::new();

    let result = ok(rig.call(json!({})));

    assert_eq!(proposed_status(&result, "fixture-custom"), "framing");
}

#[test]
fn open_phrases_make_propose_read_the_custom_phrase_as_blocked() {
    let rig = Rig::new();
    let before = rig.snapshot();

    let result = ok(rig.call(json!({"open_phrases": [PHRASE]})));

    assert_eq!(proposed_status(&result, "fixture-custom"), "blocked");
    assert_eq!(rig.snapshot(), before, "proposing still writes nothing");
}

#[test]
fn open_phrases_make_apply_write_the_custom_phrase_file_as_blocked() {
    let rig = Rig::new();

    let result = rig.apply(json!({"open_phrases": [PHRASE]}));

    assert_eq!(stems(&result, "written"), stem_set(&BARE), "{result:#}");
    let written = front_matter(&fs::read(rig.prd("fixture-custom")).unwrap());
    assert_eq!(written["status"], "blocked");
}

#[test]
fn apply_without_open_phrases_writes_the_custom_phrase_file_as_framing() {
    let rig = Rig::new();

    rig.apply(json!({}));

    let written = front_matter(&fs::read(rig.prd("fixture-custom")).unwrap());
    assert_eq!(written["status"], "framing");
}
