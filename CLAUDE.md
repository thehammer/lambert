# Lambert — project notes for Claude Code

Lambert is a hierarchical planning system. Everything in it is a node, and every
node is a markdown file whose YAML front matter is the node. See `README.md`.

## Layout

```
crates/lambert-core/        The core library.
  src/schema.rs             Node and its field types
  src/approach.rs           The one reader and writer of an approach's keys
  src/validate.rs           split (front matter offsets), parse (every fault at once)
  src/editor.rs             FrontMatterText: lossless, key-at-a-time front-matter editor
  src/engine.rs             Engine: read_view (scan → tree → links → status → sync write-back → attention), write flow, View
  src/write.rs              Conflict-safe writes, prepend, create, all-or-none Changeset
  src/history.rs            HistoryLog: history.jsonl of tool writes
  src/events/schema.rs      Event, EventType, EventRef
  src/events/store.rs       EventStore: append-only session logs, compaction, lineage_chain
  src/events/summarize.rs   SummaryStore, Summarizer trait, summarize_lineage
  src/scan.rs               Repository, Snapshot: which files are nodes, cached parse, unregistered
  src/tree.rs               Tree: navigation, Problem codes, find (closest id), effective_framer_mode
  src/gate.rs               The trivial gate: check, GateReport; at most 8 production files (test files not counted) and 200 estimated lines
  src/conflicts.rs          The conflict graph: file, interface, one level down, semantic, resolved-when
  src/joins.rs              find, busy_files: the joins of a whole plan (made twice, link, same thing) and the files too many tasks touch, pure
  src/pr_names.rs           read: the names a pull request's patches add, the words on its added lines, what could not be read, pure
  src/built.rs              compare: those names against the plan and the other PRs, the warnings, each PR's check, pure
  src/replay.rs             run: joins and warnings over a finished plan from saved PR facts; writes nothing
  examples/replay.rs        The replay's command line
  src/joins/statements.rs   The word rules that read "X supplies `y`" out of a commits_to line
  src/resolve.rs            plan: the edits of a resolution (reorder, merge, resolution node, accept, record semantic), pure
  src/sources.rs            LinkSources (the host boundary), JobFacts, DocPrint, PrFacts, PrNamesFact
  src/links.rs              link_all: derived job/PR links per node with linked_via
  src/status.rs             compute: task/goal status, progress, first-try, activity; sync_plan; Reason, FrameRunView
  src/render.rs             row_json, node_json, list_json: the board's JSON shapes over computed inputs
  src/runs.rs               RunRecord, RunStore: frame-run records, one JSON file per run; latest, overlap, fail_leftovers
  src/board.rs              attention (the thirteen Reasons), Filters/Depth/matches, order (the board's urgency order)
  src/ops/mod.rs            ToolError, OpContext, NAMES, is_write, is_async, target, call (dispatch, one marked block per family)
  src/ops/job_plan.rs       lambert.job_plan: writes and links the job plan for a ready task
  src/ops/joins.rs          lambert.joins (the report, with PR warnings) and lambert.join_settle (stores an answer to a join or a warning); the limit on extra tasks
  src/ops/descriptors.rs    descriptors(): the 17 tool input schemas
  src/clock.rs              Clock, SystemClock, FixedClock, Chicago date helpers
  src/config.rs             LambertSettings: what the host fills from its config
  tests/files.rs            The file-layer rules as tests, over synthetic fixtures
  tests/events.rs           The event-store rules as tests
  tests/scan.rs, tests/gate.rs, tests/tree.rs, tests/conflicts.rs, tests/resolve.rs  The scan, gate, tree, conflict and resolution rules as tests
  tests/links.rs, tests/common/mod.rs  The link rules as tests; FakeSources helper
  tests/status.rs           The status, roll-up, progress, first-try, activity and sync rules as tests
  tests/render.rs           The row, node-answer and list-envelope shapes as tests
  tests/ops_core.rs         The operation-core rules as tests: descriptors, write classification, argument checks, pending answers
  tests/ops_job_plan.rs     The job-plan text, refusal, regeneration and linking rules as tests
  tests/joins.rs, tests/ops_joins.rs  The join rules as tests: what is a join; reporting, answering, holding and reopening
  tests/pr_names.rs, tests/built.rs, tests/replay.rs  The rules for reading a PR's names, comparing them, and replaying a plan
  tests/runs.rs             The run-store rules as tests
  tests/board.rs            The attention, filter and ordering rules as tests
  tests/engine.rs           The read-view, status write-back and write-flow rules as tests
  tests/fixtures/files/     Synthetic node files
  tests/fixtures/board/     Synthetic lambert root with a framed tree and plan files
  tests/fixtures/replay/    Synthetic plan (flat nodes/) and PR facts for the replay
  tests/fixtures/tree/      Synthetic lambert root (prds, children, broken files)
```

## Rules

- **`lambert-core` never depends on a host.** No Nostromo or Mother code, no host
  paths (`~/.mother`, `~/.nostromo`, `~/.config`), no env var read for a
  location. The host passes every directory and every external fact (jobs, PR
  states, callers) through types and traits the crate defines.
- **No async runtime in the library.** `async-trait` and `futures` are allowed
  when a later slice needs them; `tokio` only as a dev-dependency. File I/O is
  allowed: files are the store.
- **Stored shapes are a contract.** Node front matter, `history.jsonl` lines and
  (later) the event log and run records are read back from disk. Changes are
  additive.
- **Public repo: synthetic fixtures only.** No organisation, host, person or
  private repository names in code, comments, fixtures, docs or PR text.
- **Behaviour changes come with a test** under `crates/lambert-core/tests/`,
  named as a sentence stating the rule.

## Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
