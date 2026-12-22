//! The event-store rules, stated as tests.
//!
//! Every test works in its own temp dir and builds its events by calling
//! `append`; nothing here reads a fixture file. All ids, titles and payloads
//! are synthetic.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, TimeZone, Utc};
use futures::executor::block_on;
use lambert_core::events::schema::{Event, EventRef, EventType};
use lambert_core::events::store::{Chain, ChainEntry, EventStore, EventStoreError};
use lambert_core::events::summarize::LineageError;
use lambert_core::events::summarize::{
    summarize_lineage, SummarizeError, Summarized, Summarizer, Summary, SummaryStore,
};
use lambert_core::schema::Node;
use lambert_core::validate::parse;
use serde_json::{json, Value};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A fixed instant `minutes` after the start of the synthetic timeline.
fn ts(minutes: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap() + Duration::minutes(minutes)
}

fn open(dir: &TempDir) -> EventStore {
    EventStore::open(dir.path().to_path_buf())
}

fn session_file(dir: &TempDir, session: &str) -> PathBuf {
    dir.path().join(format!("{session}.jsonl"))
}

fn add(
    store: &EventStore,
    session: &str,
    event_type: EventType,
    payload: Value,
    at: DateTime<Utc>,
) -> EventRef {
    store
        .append(session, event_type, payload, at)
        .expect("append succeeds")
}

fn indexes(events: &[Event]) -> Vec<u64> {
    events.iter().map(|e| e.index).collect()
}

fn lines_of(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// Build a node from inline front matter. `parent` makes it a child task,
/// `lineage` is `(session_id, event_index, epoch)`.
fn node(id: &str, parent: Option<&str>, lineage: Option<(&str, u64, u32)>) -> Node {
    let mut yaml = format!("node_id: {id}\ntitle: Synthetic node {id}\n");
    match parent {
        None => yaml.push_str("grain: goal\nstatus: ready\nparent_id: null\npriority: high\n"),
        Some(p) => yaml.push_str(&format!("grain: goal\nstatus: ready\nparent_id: {p}\n")),
    }
    if let Some((session, index, epoch)) = lineage {
        yaml.push_str(&format!(
            "lineage:\n  session_id: {session}\n  event_index: {index}\n  epoch: {epoch}\n"
        ));
    }
    yaml.push_str("created: 2026-12-01\nupdated: 2026-12-02\n");
    parse(&yaml).unwrap_or_else(|p| panic!("synthetic node {id} should parse: {p:?}"))
}

fn node_map(nodes: &[&Node]) -> HashMap<String, Node> {
    nodes
        .iter()
        .map(|n| (n.node_id.clone(), (*n).clone()))
        .collect()
}

fn no_summaries(dir: &TempDir) -> SummaryStore {
    SummaryStore::open(dir.path().join("summaries"))
}

/// A comparable projection of a chain entry.
#[derive(Debug, Clone, PartialEq)]
enum Shape {
    Ev(String, u64),
    Sum(String),
    Boundary(u32, String, DateTime<Utc>),
}

fn shape(chain: &Chain) -> Vec<Shape> {
    chain
        .entries
        .iter()
        .map(|e| match e {
            ChainEntry::Event(ev) => Shape::Ev(ev.session_id.clone(), ev.index),
            ChainEntry::Summary(s) => Shape::Sum(s.summary_id.clone()),
            ChainEntry::EpochBoundary {
                epoch,
                change_summary,
                at,
            } => Shape::Boundary(*epoch, change_summary.clone(), *at),
        })
        .collect()
}

fn ev(session: &str, index: u64) -> Shape {
    Shape::Ev(session.to_string(), index)
}

fn revised(root: &str, epoch: u32, summary: &str) -> Value {
    json!({"root_id": root, "epoch": epoch, "change_summary": summary})
}

fn make_summary(
    id: &str,
    node_id: &str,
    session: &str,
    from: u64,
    through: u64,
    lineage_index: u64,
) -> Summary {
    Summary {
        summary_id: id.to_string(),
        covers_from: EventRef {
            session_id: session.to_string(),
            event_index: from,
        },
        covers_through: EventRef {
            session_id: session.to_string(),
            event_index: through,
        },
        covers_epochs: vec![],
        content: format!("content of {id}"),
        created_at: ts(500),
        node_id: node_id.to_string(),
        lineage: EventRef {
            session_id: session.to_string(),
            event_index: lineage_index,
        },
    }
}

// ---------------------------------------------------------------------------
// LEV-1: append and read
// ---------------------------------------------------------------------------

#[test]
fn starting_a_session_writes_nothing_until_the_first_append() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let session = store.start_session();
    assert!(!session.is_empty());
    assert_ne!(session, store.start_session(), "each session id is new");
    assert!(!session_file(&dir, &session).exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn ten_appended_events_become_ten_json_lines_in_the_session_file() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let session = store.start_session();
    for i in 0..10u64 {
        add(
            &store,
            &session,
            EventType::NodeCreated,
            json!({"n": i}),
            ts(i as i64),
        );
    }

    let lines = lines_of(&session_file(&dir, &session));
    assert_eq!(lines.len(), 10);
    for (i, line) in lines.iter().enumerate() {
        let v: Value = serde_json::from_str(line).expect("each line is one JSON object");
        assert_eq!(v["session_id"], json!(session));
        assert_eq!(v["index"], json!(i));
        assert_eq!(v["event_type"], json!("NodeCreated"));
        assert_eq!(v["payload"], json!({"n": i}));
        assert!(v["timestamp"].is_string());
    }
}

#[test]
fn append_returns_a_reference_to_the_event_it_wrote() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let session = store.start_session();
    for i in 0..3u64 {
        let r = add(
            &store,
            &session,
            EventType::QuestionRaised,
            json!({}),
            ts(0),
        );
        assert_eq!(r.session_id, session);
        assert_eq!(r.event_index, i);
    }
}

#[test]
fn read_session_returns_every_event_in_order_with_indexes_from_zero() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let session = store.start_session();
    for i in 0..10u64 {
        add(
            &store,
            &session,
            EventType::NodeCreated,
            json!({"n": i}),
            ts(i as i64),
        );
    }

    let events = store.read_session(&session).unwrap();
    assert_eq!(indexes(&events), (0..10).collect::<Vec<u64>>());
    for (i, e) in events.iter().enumerate() {
        assert_eq!(e.session_id, session);
        assert_eq!(e.payload, json!({"n": i}));
        assert_eq!(e.timestamp, ts(i as i64));
        assert!(e.event_type == EventType::NodeCreated);
    }
}

#[test]
fn every_event_type_survives_a_write_and_read() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let session = store.start_session();
    let all = [
        EventType::NodeCreated,
        EventType::NodeDecomposed,
        EventType::ConflictDetected,
        EventType::QuestionRaised,
        EventType::QuestionAnswered,
        EventType::ApproachCommitted,
        EventType::RequirementsRevised,
        EventType::LineageSummaryCreated,
    ];
    for (i, t) in all.iter().enumerate() {
        add(&store, &session, *t, json!({}), ts(i as i64));
    }
    let events = store.read_session(&session).unwrap();
    assert_eq!(events.len(), all.len());
    for (event, expected) in events.iter().zip(all.iter()) {
        assert!(&event.event_type == expected);
    }
}

#[test]
fn reading_an_unknown_session_reports_session_not_found() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let result = store.read_session("no-such-session");
    assert!(
        matches!(&result, Err(EventStoreError::SessionNotFound(id)) if id == "no-such-session"),
        "expected SessionNotFound(\"no-such-session\")"
    );
}

#[test]
fn sessions_lists_every_session_that_has_events() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let a = store.start_session();
    let b = store.start_session();
    let unused = store.start_session();
    add(&store, &a, EventType::NodeCreated, json!({}), ts(0));
    add(&store, &b, EventType::NodeCreated, json!({}), ts(1));

    let listed: HashSet<String> = store.sessions().unwrap().into_iter().collect();
    assert_eq!(listed, HashSet::from([a, b]));
    assert!(!listed.contains(&unused));
}

#[test]
fn malformed_lines_are_skipped_when_reading() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let session = store.start_session();
    add(
        &store,
        &session,
        EventType::NodeCreated,
        json!({"n": 0}),
        ts(0),
    );
    add(
        &store,
        &session,
        EventType::NodeCreated,
        json!({"n": 1}),
        ts(1),
    );

    let path = session_file(&dir, &session);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "this is not json at all").unwrap();
    writeln!(file).unwrap();
    writeln!(file, "{{\"half\": \"an object\"").unwrap();
    drop(file);

    let events = store.read_session(&session).unwrap();
    assert_eq!(indexes(&events), vec![0, 1]);
}

#[test]
fn the_next_index_continues_after_the_last_valid_line() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let session = store.start_session();
    add(
        &store,
        &session,
        EventType::NodeCreated,
        json!({"n": 0}),
        ts(0),
    );
    add(
        &store,
        &session,
        EventType::NodeCreated,
        json!({"n": 1}),
        ts(1),
    );

    let path = session_file(&dir, &session);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "garbage after the last valid line").unwrap();
    drop(file);

    let next = add(
        &store,
        &session,
        EventType::NodeCreated,
        json!({"n": 2}),
        ts(2),
    );
    assert_eq!(next.event_index, 2);
    let events = store.read_session(&session).unwrap();
    assert_eq!(indexes(&events), vec![0, 1, 2]);
}

#[test]
fn a_reopened_store_continues_the_index_sequence() {
    let dir = TempDir::new().unwrap();
    let session = {
        let store = open(&dir);
        let session = store.start_session();
        add(&store, &session, EventType::NodeCreated, json!({}), ts(0));
        add(&store, &session, EventType::NodeCreated, json!({}), ts(1));
        session
    };
    let reopened = open(&dir);
    let next = add(
        &reopened,
        &session,
        EventType::NodeCreated,
        json!({}),
        ts(2),
    );
    assert_eq!(next.event_index, 2);
    assert_eq!(
        indexes(&reopened.read_session(&session).unwrap()),
        vec![0, 1, 2]
    );
}

#[test]
fn concurrent_appends_to_one_session_get_unique_consecutive_indexes() {
    const THREADS: usize = 8;
    const PER_THREAD: usize = 25;
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let session = store.start_session();

    let mut returned: Vec<u64> = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                let store = &store;
                let session = &session;
                scope.spawn(move || {
                    (0..PER_THREAD)
                        .map(|i| {
                            store
                                .append(
                                    session,
                                    EventType::NodeCreated,
                                    json!({"thread": t, "i": i}),
                                    ts(0),
                                )
                                .unwrap()
                                .event_index
                        })
                        .collect::<Vec<u64>>()
                })
            })
            .collect();
        for h in handles {
            returned.extend(h.join().unwrap());
        }
    });

    let total = (THREADS * PER_THREAD) as u64;
    returned.sort_unstable();
    assert_eq!(returned, (0..total).collect::<Vec<u64>>());

    let events = store.read_session(&session).unwrap();
    assert_eq!(indexes(&events), (0..total).collect::<Vec<u64>>());
    assert_eq!(
        lines_of(&session_file(&dir, &session)).len(),
        total as usize
    );
}

// ---------------------------------------------------------------------------
// LEV-2: compaction
// ---------------------------------------------------------------------------

const THRESHOLD: u64 = 4096;

fn pad() -> String {
    "x".repeat(100)
}

type KeepProvider = Arc<dyn Fn(&str) -> HashSet<u64> + Send + Sync>;

fn keep_only(session: &str, kept: &[u64]) -> KeepProvider {
    let session = session.to_string();
    let kept: HashSet<u64> = kept.iter().copied().collect();
    Arc::new(move |s: &str| {
        if s == session {
            kept.clone()
        } else {
            HashSet::new()
        }
    })
}

/// Writes 40 padded events (indexes 0..=39) to `a` through a store whose
/// threshold is out of reach, so nothing compacts during setup.
fn fill_session(dir: &TempDir, a: &str, count: u64) {
    let setup = EventStore::open_with_threshold(dir.path().to_path_buf(), 1 << 30);
    for i in 0..count {
        add(
            &setup,
            a,
            EventType::NodeCreated,
            json!({"n": i, "pad": pad()}),
            ts(i as i64),
        );
    }
    assert!(
        fs::metadata(session_file(dir, a)).unwrap().len() > THRESHOLD,
        "test setup: the session file must exceed the compaction threshold"
    );
}

#[test]
fn compaction_keeps_referenced_and_provider_kept_events_and_drops_the_rest() {
    let dir = TempDir::new().unwrap();
    let a = "session-a".to_string();
    let b = "session-b".to_string();
    fill_session(&dir, &a, 40);

    // Another session refers into `a` from nested positions in its payloads.
    let setup = EventStore::open_with_threshold(dir.path().to_path_buf(), 1 << 30);
    add(&setup, &b, EventType::NodeCreated, json!({}), ts(100));
    add(
        &setup,
        &b,
        EventType::QuestionRaised,
        json!({"outer": {"deep": [{"session_id": a, "event_index": 20}]}}),
        ts(101),
    );
    add(
        &setup,
        &b,
        EventType::QuestionAnswered,
        json!({"link": {"session_id": a, "event_index": 21}}),
        ts(102),
    );

    // The appending store keeps index 30 for `a` through its provider. The
    // final appended event refers to index 7 of its own session, and to an
    // index of some other session that must not protect anything in `a`.
    let store = EventStore::open_with_threshold(dir.path().to_path_buf(), THRESHOLD)
        .with_keep(keep_only(&a, &[30]));
    let last = add(
        &store,
        &a,
        EventType::ApproachCommitted,
        json!({"n": 40, "refs": [
            {"session_id": a, "event_index": 7},
            {"session_id": "some-other-session", "event_index": 22}
        ]}),
        ts(40),
    );
    assert_eq!(last.event_index, 40);

    let kept = store.read_session(&a).unwrap();
    assert_eq!(
        indexes(&kept),
        vec![7, 20, 21, 30, 40],
        "kept: same-session ref, cross-session refs, provider-kept, final"
    );
    assert_eq!(kept[0].payload["n"], json!(7), "kept events are unchanged");
    assert_eq!(kept[3].payload["n"], json!(30));
    assert!(
        fs::metadata(session_file(&dir, &a)).unwrap().len() < THRESHOLD,
        "compaction brings the file back under the threshold"
    );

    // The referencing session is untouched, and no temp files are left behind.
    assert_eq!(indexes(&store.read_session(&b).unwrap()), vec![0, 1, 2]);
    let mut names: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, vec!["session-a.jsonl", "session-b.jsonl"]);
}

#[test]
fn compaction_always_keeps_the_final_event_and_never_reuses_an_index() {
    let dir = TempDir::new().unwrap();
    let a = "session-a".to_string();
    fill_session(&dir, &a, 40);

    let store = EventStore::open_with_threshold(dir.path().to_path_buf(), THRESHOLD);
    let last = add(
        &store,
        &a,
        EventType::NodeCreated,
        json!({"n": 40, "pad": pad()}),
        ts(40),
    );
    assert_eq!(last.event_index, 40);
    assert_eq!(
        indexes(&store.read_session(&a).unwrap()),
        vec![40],
        "nothing referenced or provider-kept: only the final event remains"
    );

    let next = add(&store, &a, EventType::NodeCreated, json!({}), ts(41));
    assert_eq!(
        next.event_index, 41,
        "indexes continue past the compacted tail"
    );
    assert_eq!(indexes(&store.read_session(&a).unwrap()), vec![40, 41]);
}

#[test]
fn the_index_sequence_continues_after_compaction_when_the_store_is_reopened() {
    let dir = TempDir::new().unwrap();
    let a = "session-a".to_string();
    fill_session(&dir, &a, 40);
    let store = EventStore::open_with_threshold(dir.path().to_path_buf(), THRESHOLD);
    add(&store, &a, EventType::NodeCreated, json!({}), ts(40));
    drop(store);

    let reopened = EventStore::open_with_threshold(dir.path().to_path_buf(), THRESHOLD);
    let next = add(&reopened, &a, EventType::NodeCreated, json!({}), ts(41));
    assert_eq!(next.event_index, 41);
}

#[test]
fn a_session_file_under_the_threshold_is_never_compacted() {
    let dir = TempDir::new().unwrap();
    let store = EventStore::open_with_threshold(dir.path().to_path_buf(), THRESHOLD);
    let session = store.start_session();
    for i in 0..5u64 {
        add(
            &store,
            &session,
            EventType::NodeCreated,
            json!({"n": i}),
            ts(i as i64),
        );
    }
    assert_eq!(
        indexes(&store.read_session(&session).unwrap()),
        vec![0, 1, 2, 3, 4]
    );
}

// ---------------------------------------------------------------------------
// LEV-3: lineage chain across sessions, epochs
// ---------------------------------------------------------------------------

struct Family {
    dir: TempDir,
    store: EventStore,
    sa: String,
    sb: String,
    sc: String,
    root: Node,
    child: Node,
    leaf: Node,
    nodes: HashMap<String, Node>,
}

/// Root, child and grandchild, each anchored in its own session, with
/// timestamps interleaved across the three sessions:
///
/// ```text
/// minute   0  10  20  30  40*  50  60  70  80*  (90, 95, 99 are past anchors)
/// session  A0  A1  A2  B0  B1   B2  B3  C0  C1   A3  B4  C2
/// ```
///
/// `*` marks a RequirementsRevised event for the root (epochs 1 and 2); A3 is
/// a third revision that lies beyond every anchor.
fn family() -> Family {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let sa = store.start_session();
    let sb = store.start_session();
    let sc = store.start_session();

    // Appended out of timestamp order on purpose.
    add(
        &store,
        &sc,
        EventType::NodeCreated,
        json!({"at": "C0"}),
        ts(70),
    );
    add(
        &store,
        &sc,
        EventType::RequirementsRevised,
        revised("demo-root", 2, "Budget cut"),
        ts(80),
    );
    add(
        &store,
        &sc,
        EventType::QuestionRaised,
        json!({"at": "C2"}),
        ts(99),
    );

    add(
        &store,
        &sa,
        EventType::NodeCreated,
        json!({"at": "A0"}),
        ts(0),
    );
    add(
        &store,
        &sa,
        EventType::QuestionRaised,
        json!({"at": "A1"}),
        ts(10),
    );
    add(
        &store,
        &sa,
        EventType::NodeDecomposed,
        json!({"at": "A2"}),
        ts(20),
    );
    add(
        &store,
        &sa,
        EventType::RequirementsRevised,
        revised("demo-root", 3, "Beyond every anchor"),
        ts(90),
    );

    add(
        &store,
        &sb,
        EventType::NodeCreated,
        json!({"at": "B0"}),
        ts(30),
    );
    add(
        &store,
        &sb,
        EventType::RequirementsRevised,
        revised("demo-root", 1, "Scope narrowed"),
        ts(40),
    );
    add(
        &store,
        &sb,
        EventType::QuestionAnswered,
        json!({"at": "B2"}),
        ts(50),
    );
    add(
        &store,
        &sb,
        EventType::ApproachCommitted,
        json!({"at": "B3"}),
        ts(60),
    );
    add(
        &store,
        &sb,
        EventType::QuestionRaised,
        json!({"at": "B4"}),
        ts(95),
    );

    // A different root's revision must never count towards demo-root.
    let sd = store.start_session();
    add(
        &store,
        &sd,
        EventType::RequirementsRevised,
        revised("other-root", 1, "Unrelated"),
        ts(55),
    );

    let root = node("demo-root", None, Some((&sa, 2, 0)));
    let child = node("demo-root.child", Some("demo-root"), Some((&sb, 3, 1)));
    let leaf = node("demo-root.leaf", Some("demo-root.child"), Some((&sc, 1, 2)));
    let nodes = node_map(&[&root, &child, &leaf]);
    Family {
        dir,
        store,
        sa,
        sb,
        sc,
        root,
        child,
        leaf,
        nodes,
    }
}

#[test]
fn a_three_level_chain_crosses_sessions_in_timestamp_order_with_epoch_boundaries() {
    let f = family();
    let summaries = no_summaries(&f.dir);
    let chain = f
        .store
        .lineage_chain(&f.leaf, &f.nodes, &summaries, false)
        .unwrap();

    assert_eq!(
        shape(&chain),
        vec![
            ev(&f.sa, 0),
            ev(&f.sa, 1),
            ev(&f.sa, 2),
            ev(&f.sb, 0),
            ev(&f.sb, 1),
            Shape::Boundary(1, "Scope narrowed".into(), ts(40)),
            ev(&f.sb, 2),
            ev(&f.sb, 3),
            ev(&f.sc, 0),
            ev(&f.sc, 1),
            Shape::Boundary(2, "Budget cut".into(), ts(80)),
        ]
    );
    assert_eq!(chain.total_events, 9);
    assert_eq!(chain.epochs, vec![1, 2]);
}

#[test]
fn each_ancestor_contributes_only_events_up_to_its_own_anchor() {
    let f = family();
    let summaries = no_summaries(&f.dir);

    let from_root = f
        .store
        .lineage_chain(&f.root, &f.nodes, &summaries, false)
        .unwrap();
    assert_eq!(
        shape(&from_root),
        vec![ev(&f.sa, 0), ev(&f.sa, 1), ev(&f.sa, 2)]
    );
    assert_eq!(from_root.total_events, 3);
    assert!(from_root.epochs.is_empty());

    let from_child = f
        .store
        .lineage_chain(&f.child, &f.nodes, &summaries, false)
        .unwrap();
    assert_eq!(from_child.total_events, 7);
    assert_eq!(from_child.epochs, vec![1]);
    assert!(
        !shape(&from_child).contains(&ev(&f.sc, 0)),
        "a descendant's session does not appear in an ancestor's chain"
    );
}

#[test]
fn a_node_without_its_own_lineage_still_gets_its_ancestors_events() {
    let f = family();
    let summaries = no_summaries(&f.dir);
    let bare = node("demo-root.bare", Some("demo-root.child"), None);
    let mut nodes = f.nodes.clone();
    nodes.insert(bare.node_id.clone(), bare.clone());

    let chain = f
        .store
        .lineage_chain(&bare, &nodes, &summaries, false)
        .unwrap();
    let expected = f
        .store
        .lineage_chain(&f.child, &f.nodes, &summaries, false)
        .unwrap();
    assert_eq!(shape(&chain), shape(&expected));
    assert_eq!(chain.total_events, 7);
}

#[test]
fn anchors_in_the_same_session_contribute_each_event_once() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let s = store.start_session();
    for i in 0..6u64 {
        add(&store, &s, EventType::NodeCreated, json!({}), ts(i as i64));
    }
    let root = node("demo-root", None, Some((&s, 2, 0)));
    let child = node("demo-root.child", Some("demo-root"), Some((&s, 4, 0)));
    let nodes = node_map(&[&root, &child]);

    let chain = store
        .lineage_chain(&child, &nodes, &no_summaries(&dir), false)
        .unwrap();
    assert_eq!(
        shape(&chain),
        (0..=4).map(|i| ev(&s, i)).collect::<Vec<Shape>>()
    );
    assert_eq!(chain.total_events, 5);
}

#[test]
fn current_epoch_counts_requirements_revisions_for_that_root_across_all_sessions() {
    let f = family();
    assert_eq!(f.store.current_epoch("demo-root").unwrap(), 3);
    assert_eq!(f.store.current_epoch("other-root").unwrap(), 1);
    assert_eq!(f.store.current_epoch("never-revised-root").unwrap(), 0);
}

// ---------------------------------------------------------------------------
// LEV-4: summaries collapse a range; expanding restores it
// ---------------------------------------------------------------------------

/// One session with events 0..=5; the root is anchored at 5 and event 2 is a
/// requirements revision.
fn summarised_session() -> (TempDir, EventStore, String, Node, HashMap<String, Node>) {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let s = store.start_session();
    add(&store, &s, EventType::NodeCreated, json!({"at": 0}), ts(0));
    add(
        &store,
        &s,
        EventType::QuestionRaised,
        json!({"at": 1}),
        ts(10),
    );
    add(
        &store,
        &s,
        EventType::RequirementsRevised,
        revised("demo-root", 1, "Scope narrowed"),
        ts(20),
    );
    add(
        &store,
        &s,
        EventType::QuestionAnswered,
        json!({"at": 3}),
        ts(30),
    );
    add(
        &store,
        &s,
        EventType::NodeDecomposed,
        json!({"at": 4}),
        ts(40),
    );
    add(
        &store,
        &s,
        EventType::ApproachCommitted,
        json!({"at": 5}),
        ts(50),
    );
    let root = node("demo-root", None, Some((&s, 5, 1)));
    let nodes = node_map(&[&root]);
    (dir, store, s, root, nodes)
}

#[test]
fn a_covering_summary_replaces_its_events_with_one_entry_when_not_expanded() {
    let (dir, store, s, root, nodes) = summarised_session();
    let summaries = no_summaries(&dir);
    summaries
        .save(&make_summary("sum-one", "demo-root", &s, 1, 3, 5))
        .unwrap();

    let chain = store
        .lineage_chain(&root, &nodes, &summaries, false)
        .unwrap();
    assert_eq!(
        shape(&chain),
        vec![
            ev(&s, 0),
            Shape::Sum("sum-one".into()),
            Shape::Boundary(1, "Scope narrowed".into(), ts(20)),
            ev(&s, 4),
            ev(&s, 5),
        ],
        "one Summary at the first covered event; the epoch boundary survives"
    );
    assert_eq!(chain.total_events, 6, "total counts the underlying events");
    assert_eq!(chain.epochs, vec![1]);
    let summary = chain
        .entries
        .iter()
        .find_map(|e| match e {
            ChainEntry::Summary(s) => Some(s),
            _ => None,
        })
        .unwrap();
    assert_eq!(summary.content, "content of sum-one");
}

#[test]
fn expanding_inlines_the_summarised_events_and_emits_no_summary_entries() {
    let (dir, store, s, root, nodes) = summarised_session();
    let summaries = no_summaries(&dir);
    summaries
        .save(&make_summary("sum-one", "demo-root", &s, 1, 3, 5))
        .unwrap();

    let chain = store
        .lineage_chain(&root, &nodes, &summaries, true)
        .unwrap();
    assert_eq!(
        shape(&chain),
        vec![
            ev(&s, 0),
            ev(&s, 1),
            ev(&s, 2),
            Shape::Boundary(1, "Scope narrowed".into(), ts(20)),
            ev(&s, 3),
            ev(&s, 4),
            ev(&s, 5),
        ]
    );
    assert_eq!(chain.total_events, 6);
    assert!(!shape(&chain).iter().any(|e| matches!(e, Shape::Sum(_))));
}

#[test]
fn a_chain_without_summaries_is_the_same_expanded_or_not() {
    let (dir, store, _s, root, nodes) = summarised_session();
    let summaries = no_summaries(&dir);
    let collapsed = store
        .lineage_chain(&root, &nodes, &summaries, false)
        .unwrap();
    let expanded = store
        .lineage_chain(&root, &nodes, &summaries, true)
        .unwrap();
    assert_eq!(shape(&collapsed), shape(&expanded));
}

#[test]
fn a_summary_stored_for_an_ancestor_collapses_that_ancestors_events_in_a_descendants_chain() {
    let f = family();
    let summaries = no_summaries(&f.dir);
    // The root's own events 0..=1 in session A.
    summaries
        .save(&make_summary("root-sum", "demo-root", &f.sa, 0, 1, 2))
        .unwrap();

    let chain = f
        .store
        .lineage_chain(&f.child, &f.nodes, &summaries, false)
        .unwrap();
    let shapes = shape(&chain);
    assert_eq!(shapes[0], Shape::Sum("root-sum".into()));
    assert_eq!(shapes[1], ev(&f.sa, 2));
    assert_eq!(chain.total_events, 7);
}

#[test]
fn a_summary_for_an_unrelated_node_does_not_collapse_anything() {
    let (dir, store, s, root, nodes) = summarised_session();
    let summaries = no_summaries(&dir);
    summaries
        .save(&make_summary("stranger", "some-other-node", &s, 1, 3, 5))
        .unwrap();
    let chain = store
        .lineage_chain(&root, &nodes, &summaries, false)
        .unwrap();
    assert!(!shape(&chain).iter().any(|e| matches!(e, Shape::Sum(_))));
}

// ---------------------------------------------------------------------------
// LEV-5: no lineage anywhere
// ---------------------------------------------------------------------------

#[test]
fn a_node_with_no_lineage_and_no_ancestor_with_one_has_an_empty_chain() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    // Events exist in the store, but nothing anchors this family to them.
    let s = store.start_session();
    add(&store, &s, EventType::NodeCreated, json!({}), ts(0));

    let root = node("demo-root", None, None);
    let child = node("demo-root.child", Some("demo-root"), None);
    let nodes = node_map(&[&root, &child]);
    for expand in [false, true] {
        let chain = store
            .lineage_chain(&child, &nodes, &no_summaries(&dir), expand)
            .unwrap();
        assert!(chain.entries.is_empty());
        assert_eq!(chain.total_events, 0);
        assert!(chain.epochs.is_empty());
    }
}

// ---------------------------------------------------------------------------
// SummaryStore
// ---------------------------------------------------------------------------

#[test]
fn a_saved_summary_is_one_json_file_named_for_its_id_and_reads_back_whole() {
    let dir = TempDir::new().unwrap();
    let summaries = SummaryStore::open(dir.path().join("summaries"));
    let saved = make_summary("sum-roundtrip", "demo-root", "session-a", 0, 4, 5);
    summaries.save(&saved).unwrap();

    assert!(dir.path().join("summaries/sum-roundtrip.json").is_file());
    let back = summaries.get("sum-roundtrip").unwrap().expect("present");
    assert_eq!(back.summary_id, saved.summary_id);
    assert_eq!(back.content, saved.content);
    assert_eq!(back.node_id, saved.node_id);
    assert_eq!(back.created_at, saved.created_at);
    assert!(back.covers_from == saved.covers_from);
    assert!(back.covers_through == saved.covers_through);
    assert!(back.lineage == saved.lineage);
    assert!(summaries.get("no-such-summary").unwrap().is_none());
}

#[test]
fn all_for_node_returns_only_that_nodes_summaries_and_is_empty_for_a_missing_dir() {
    let dir = TempDir::new().unwrap();
    let summaries = SummaryStore::open(dir.path().join("not-created-yet"));
    assert!(summaries.all_for_node("demo-root").unwrap().is_empty());

    summaries
        .save(&make_summary("one", "demo-root", "session-a", 0, 2, 3))
        .unwrap();
    summaries
        .save(&make_summary("two", "demo-root", "session-a", 3, 5, 6))
        .unwrap();
    summaries
        .save(&make_summary("three", "other-node", "session-a", 0, 5, 6))
        .unwrap();

    let ids: HashSet<String> = summaries
        .all_for_node("demo-root")
        .unwrap()
        .into_iter()
        .map(|s| s.summary_id)
        .collect();
    assert_eq!(ids, HashSet::from(["one".to_string(), "two".to_string()]));
}

#[test]
fn covering_returns_summaries_whose_range_contains_the_whole_requested_range() {
    let dir = TempDir::new().unwrap();
    let summaries = SummaryStore::open(dir.path().join("summaries"));
    summaries
        .save(&make_summary("wide", "demo-root", "session-a", 0, 9, 10))
        .unwrap();
    summaries
        .save(&make_summary("narrow", "demo-root", "session-a", 3, 5, 10))
        .unwrap();
    summaries
        .save(&make_summary(
            "elsewhere",
            "demo-root",
            "session-b",
            0,
            9,
            10,
        ))
        .unwrap();

    let r = |s: &str, i: u64| EventRef {
        session_id: s.to_string(),
        event_index: i,
    };
    let ids = |found: Vec<Summary>| -> HashSet<String> {
        found.into_iter().map(|s| s.summary_id).collect()
    };

    let inner = ids(summaries
        .covering(&r("session-a", 3), &r("session-a", 5))
        .unwrap());
    assert_eq!(
        inner,
        HashSet::from(["wide".to_string(), "narrow".to_string()])
    );

    let outer = ids(summaries
        .covering(&r("session-a", 2), &r("session-a", 5))
        .unwrap());
    assert_eq!(outer, HashSet::from(["wide".to_string()]));

    let none = summaries
        .covering(&r("session-a", 0), &r("session-a", 10))
        .unwrap();
    assert!(none.is_empty());
}

// ---------------------------------------------------------------------------
// LEV-6: summarize_lineage
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Outcome {
    Succeed,
    OutOfBudget,
    Fail,
}

struct FakeSummarizer {
    outcome: Outcome,
    calls: AtomicUsize,
    seen: Mutex<Vec<Vec<u64>>>,
}

impl FakeSummarizer {
    fn new(outcome: Outcome) -> Self {
        Self {
            outcome,
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Summarizer for FakeSummarizer {
    async fn summarize(
        &self,
        events: &[Event],
        _budget_usd: f64,
    ) -> Result<Summarized, SummarizeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(indexes(events));
        match self.outcome {
            Outcome::Succeed => Ok(Summarized {
                content: "A synthetic summary of the session so far.".to_string(),
                cost_usd: 0.25,
            }),
            Outcome::OutOfBudget => Err(SummarizeError::BudgetExhausted),
            Outcome::Fail => Err(SummarizeError::Failed("boom".to_string())),
        }
    }
}

/// A session with events 0..=5 and a root anchored at event 3.
fn lineage_fixture() -> (
    TempDir,
    EventStore,
    SummaryStore,
    String,
    Node,
    HashMap<String, Node>,
) {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let s = store.start_session();
    for i in 0..6u64 {
        add(
            &store,
            &s,
            EventType::NodeCreated,
            json!({"n": i}),
            ts(i as i64),
        );
    }
    let root = node("demo-root", None, Some((&s, 3, 0)));
    let nodes = node_map(&[&root]);
    let summaries = no_summaries(&dir);
    (dir, store, summaries, s, root, nodes)
}

fn created_events(store: &EventStore, session: &str) -> Vec<Event> {
    store
        .read_session(session)
        .unwrap()
        .into_iter()
        .filter(|e| e.event_type == EventType::LineageSummaryCreated)
        .collect()
}

#[test]
fn summarizing_a_lineage_covers_its_session_from_the_first_event_through_the_anchor() {
    let (_dir, store, summaries, s, root, nodes) = lineage_fixture();
    let fake = FakeSummarizer::new(Outcome::Succeed);
    let now = ts(1000);

    let summary = block_on(summarize_lineage(
        &store, &summaries, &fake, &root, &nodes, None, 1.0, now,
    ))
    .unwrap();

    assert_eq!(summary.covers_from.session_id, s);
    assert_eq!(summary.covers_from.event_index, 0);
    assert_eq!(summary.covers_through.session_id, s);
    assert_eq!(summary.covers_through.event_index, 3);
    assert!(summary.covers_through.event_index >= summary.covers_from.event_index);
    assert_eq!(summary.node_id, "demo-root");
    assert_eq!(
        summary.content,
        "A synthetic summary of the session so far."
    );
    assert_eq!(summary.created_at, now);

    assert_eq!(fake.calls(), 1);
    assert_eq!(
        fake.seen.lock().unwrap()[0],
        vec![0, 1, 2, 3],
        "the summarizer sees the covered events and nothing past the anchor"
    );
}

#[test]
fn summarizing_appends_exactly_one_lineage_summary_created_event_and_points_at_it() {
    let (_dir, store, summaries, s, root, nodes) = lineage_fixture();
    let fake = FakeSummarizer::new(Outcome::Succeed);

    let summary = block_on(summarize_lineage(
        &store,
        &summaries,
        &fake,
        &root,
        &nodes,
        None,
        1.0,
        ts(1000),
    ))
    .unwrap();

    let created = created_events(&store, &s);
    assert_eq!(created.len(), 1);
    let event = &created[0];
    assert_eq!(event.index, 6, "appended after the six existing events");
    assert_eq!(summary.lineage.session_id, s);
    assert_eq!(summary.lineage.event_index, event.index);
    assert_eq!(event.payload["summary_id"], json!(summary.summary_id));
    assert_eq!(event.payload["content"], json!(summary.content));
    assert_eq!(event.payload["covers_from"]["event_index"], json!(0));
    assert_eq!(event.payload["covers_through"]["event_index"], json!(3));
}

#[test]
fn the_summary_is_saved_and_findable_for_its_node() {
    let (_dir, store, summaries, _s, root, nodes) = lineage_fixture();
    let fake = FakeSummarizer::new(Outcome::Succeed);

    let summary = block_on(summarize_lineage(
        &store,
        &summaries,
        &fake,
        &root,
        &nodes,
        None,
        1.0,
        ts(1000),
    ))
    .unwrap();

    let stored = summaries.get(&summary.summary_id).unwrap().expect("saved");
    assert_eq!(stored.content, summary.content);
    assert!(stored.lineage == summary.lineage);
    let for_node = summaries.all_for_node("demo-root").unwrap();
    assert_eq!(for_node.len(), 1);
    assert_eq!(for_node[0].summary_id, summary.summary_id);
}

#[test]
fn summarizing_the_same_range_again_reuses_the_existing_summary() {
    let (_dir, store, summaries, s, root, nodes) = lineage_fixture();
    let fake = FakeSummarizer::new(Outcome::Succeed);

    let first = block_on(summarize_lineage(
        &store,
        &summaries,
        &fake,
        &root,
        &nodes,
        None,
        1.0,
        ts(1000),
    ))
    .unwrap();
    let second = block_on(summarize_lineage(
        &store,
        &summaries,
        &fake,
        &root,
        &nodes,
        None,
        1.0,
        ts(2000),
    ))
    .unwrap();

    assert_eq!(second.summary_id, first.summary_id);
    assert_eq!(second.content, first.content);
    assert_eq!(
        fake.calls(),
        1,
        "the summarizer is not called for a known range"
    );
    assert_eq!(
        created_events(&store, &s).len(),
        1,
        "and nothing new is appended"
    );
    assert_eq!(summaries.all_for_node("demo-root").unwrap().len(), 1);
}

#[test]
fn summarizing_through_an_earlier_event_makes_a_new_summary_for_that_range() {
    let (_dir, store, summaries, s, root, nodes) = lineage_fixture();
    let fake = FakeSummarizer::new(Outcome::Succeed);
    let through = EventRef {
        session_id: s.clone(),
        event_index: 1,
    };

    let first = block_on(summarize_lineage(
        &store,
        &summaries,
        &fake,
        &root,
        &nodes,
        None,
        1.0,
        ts(1000),
    ))
    .unwrap();
    let narrower = block_on(summarize_lineage(
        &store,
        &summaries,
        &fake,
        &root,
        &nodes,
        Some(through),
        1.0,
        ts(1001),
    ))
    .unwrap();

    assert_ne!(narrower.summary_id, first.summary_id);
    assert_eq!(narrower.covers_from.event_index, 0);
    assert_eq!(narrower.covers_through.event_index, 1);
    assert_eq!(fake.calls(), 2);
    assert_eq!(fake.seen.lock().unwrap()[1], vec![0, 1]);
    assert_eq!(created_events(&store, &s).len(), 2);
}

#[test]
fn summarizing_a_node_without_lineage_is_refused_without_calling_the_summarizer() {
    let (_dir, store, summaries, s, _root, _nodes) = lineage_fixture();
    let bare = node("demo-bare", None, None);
    let nodes = node_map(&[&bare]);
    let fake = FakeSummarizer::new(Outcome::Succeed);

    let result = block_on(summarize_lineage(
        &store,
        &summaries,
        &fake,
        &bare,
        &nodes,
        None,
        1.0,
        ts(1000),
    ));
    assert!(matches!(result, Err(LineageError::NoLineage)));
    assert_eq!(fake.calls(), 0);
    assert!(created_events(&store, &s).is_empty());
}

#[test]
fn a_summarizer_out_of_budget_surfaces_as_budget_exhausted_and_leaves_no_trace() {
    let (_dir, store, summaries, s, root, nodes) = lineage_fixture();
    let fake = FakeSummarizer::new(Outcome::OutOfBudget);

    let result = block_on(summarize_lineage(
        &store,
        &summaries,
        &fake,
        &root,
        &nodes,
        None,
        0.0,
        ts(1000),
    ));
    assert!(matches!(result, Err(LineageError::BudgetExhausted)));
    assert!(created_events(&store, &s).is_empty());
    assert!(summaries.all_for_node("demo-root").unwrap().is_empty());
}

#[test]
fn a_failing_summarizer_surfaces_as_failed_with_its_message_and_leaves_no_trace() {
    let (_dir, store, summaries, s, root, nodes) = lineage_fixture();
    let fake = FakeSummarizer::new(Outcome::Fail);

    let result = block_on(summarize_lineage(
        &store,
        &summaries,
        &fake,
        &root,
        &nodes,
        None,
        1.0,
        ts(1000),
    ));
    match result {
        Err(LineageError::Failed(message)) => assert!(message.contains("boom"), "{message}"),
        _ => panic!("expected LineageError::Failed"),
    }
    assert!(created_events(&store, &s).is_empty());
    assert!(summaries.all_for_node("demo-root").unwrap().is_empty());
}
