# Lambert

Hierarchical planning and plan-repository system for Nostromo.

Lambert models every plan as a **node** in a tree. A PRD is a root node. Goals decompose into child nodes. Tasks are leaf nodes that execute directly as Mother jobs. The framer recursively decomposes goals until every leaf is trivially executable, detecting and resolving conflicts at each level.

## Crates

- **`lambert-core`** — node schema, validation, lossless front-matter editor, conflict-safe writes, transcript event store, tree, framer loop

## Embedding

A host opens an `Engine`, supplies a `LinkSources` implementation (its jobs,
pull requests and plan documents), and routes each `lambert.*` tool call to
`ops::call`. Before calling, the host guards writes with `ops::is_write`.
`ops::descriptors()` gives the tool names, descriptions and input schemas.

There are 17 tools. One of them, `lambert.job_plan`, writes the job plan file for a ready task (under `.claude/plans`, from the tree and the host's `job_plan` settings) and links it to the node; it does not start a job, and it will not overwrite a hand-edited plan unless asked.

## Joins

A **join** is a place where one task relies on another. `lambert.joins` reads a whole plan, at any depth, and lists the joins nobody has settled:

- **made twice**: two tasks make the same name in the same language, in different files.
- **link**: a node says that another one supplies or connects something, and no task of that other node does. A task does when it lists the name under `creates` or `changes`, or writes it as code in its own `commits_to` or `done_when`; listing it under `uses` only says that it needs it. A line that leaves the work to another node ("goal panel connects `onTap`") makes none of the names in it, however that node is written. When two goals each name the other, each of them needs such a task.
- **same thing**: names in two languages that an answer said are one thing.

Links are read from `commits_to` lines such as "Rows call `Panel.onTap`, which `demo.shell` supplies". Name the other node by its full id, or by its last part; a last part that is one plain word (`shell`) needs backticks, as it may be just a word. Keep the name of the thing in the same clause as the verb. A sentence that doesn't read this way is skipped, not guessed at.

It also lists **busy files**, which five or more unfinished tasks touch (test files don't count), with a proposed order for those tasks. The tool is read-only: like any other read, it may only bring a stored `status` up to date.

`lambert.join_settle` stores the answer, in the optional `joins` list of the lowest goal above all the sides:

| `answer` | Needs | Meaning |
|---|---|---|
| `owner` | `owner` | That task makes it, or makes the link. It can't be abandoned or superseded. |
| `first` | `first` | That task makes it; the others that aren't done come after it. |
| `separate` | `reason` | Two different things that share a name. |
| `same_thing` | `names`, `tasks` | Names in two languages are one thing. It may make a join that no check found. Refused when all the tasks are in one language. |
| `order` | | Put a busy file's tasks in the proposed order. |
| `side_by_side` | `reason` | A busy file's tasks may run together. |

Any answer may also carry a `contract` (a path in the repository) and a `proof`. Every listed join comes with a `settle` call; for a join that is also a conflict between siblings, that call is `lambert.resolve`.

Only the unstarted tasks on an open join are held: those that have one of its names in their `interfaces` or `commits_to`. A mention in a brief holds nobody. The rest of the plan carries on, and a task that has started is left alone. A held task is shown as `blocked` with its `open_joins`, and gets no job plan, but the hold is never written to a file: the stored `status` stays what it would be without joins. An open link with no unstarted task to hold is shown in the `open_joins` of the goal that is to make it, so it stays visible after the tasks that asked for it have started.

Some joins are listed and hold nothing:

- every join of an older plan, in which no task uses `interfaces.creates`;
- a join marked `finished`: every task on it is done, or, for a link, every node still to make it is (that the tasks asking for it are done does not finish it). `counts.open` leaves these out;
- a busy file.

An answered join opens again when a side's approach changes or a new side appears. An answer belongs to one join key, so a link whose names change is a new join.

If a join needs a task of its own, create it with `for_join` set to the join's key. A plan may have one such task for every 20 tasks, and always one.

## Backfill

`lambert.backfill` turns PRDs that have no front matter into unframed root nodes, in three steps. **Propose** (`{}`) is read-only: it returns the front matter it would give each file, with the evidence for every value, and lists files that already have front matter under `skipped`. Review it. **Apply** (`{ "apply": true, "overrides": { "<node_id>": { "<field>": <value> } } }`) writes the proposals plus your overrides by prepending a front-matter block, and returns a `backfill_id`. **Undo** (`{ "undo": "<backfill_id>" }`) restores the exact prior bytes of every file the backfill wrote, and leaves alone any file edited since. The undo data lives under `<state_dir>/backfills/<id>/` and is written before the first file is touched.

Propose and apply accept `open_phrases`, a list of extra lower-case phrases that count as "decisions open" in a PRD's Status line. Deployment-specific wording belongs there, passed by the operator at run time; the crate hard-codes none. Never run apply on real files without a reviewed proposal.

## The framer

`lambert.frame` turns a node into a tree whose leaves are tasks. The loop's shape is deterministic Rust; every judgment is one step on a `FrameStepper`. `ClaudeStepper` is the real one: each step is one headless `claude -p` run, started through a `HeadlessRunner` the host supplies. The crate starts no process, so the host also supplies the runner and a `FrameNotifier` that tells the operator's session when a run ends.

**What a step sees.** The node (title, body, approach), its ancestors' bodies and approaches, its siblings' approaches, the conflicts among those siblings, the children it already has, the failed jobs on the node, the answers already given to its questions, and (under context pressure) a summary of the lineage so far.

**What a step may use.** `Read`, `Grep` and `Glob`, and nothing else: no MCP server, no `Bash`, no network. The working directory is the tree root. Node and file text is data, not instructions.

**The four step kinds.** `frame_node` judges a node as a task, a decomposition or a fork. `resolve` settles the conflicts among a goal's children. `answer` answers a child's question from an ancestor, or escalates it. `pick` chooses between a question's options when the subtree runs in `pick_and_record` mode.

**Proposals, `apply` and `apply_immediately`.** A run edits an in-memory draft and touches no file. By default it ends `proposed`, with its proposal stored on the run record; `{ "node_id": "...", "apply": "<run_id>" }` writes it (refused as stale if the subtree changed since). `apply_immediately: true` applies the result as soon as the run ends, and the run ends `applied`. A run that meets a question nothing above it answers ends `needs_operator`.

**Escalation and `framer_mode`.** A question goes up the ancestors until one answers it; if none does, it surfaces to the operator. A subtree whose effective `framer_mode` is `pick_and_record` never waits: a `pick` step chooses and the choice is recorded for review.

**Caps and settings.** The host fills `LambertSettings`:

| Setting | Default | Meaning |
| --- | --- | --- |
| `framer_model` | `opus` | model for every step and summary |
| `framer_step_budget_usd` | 2 | spend cap of one step |
| `framer_run_budget_usd` | 25 | spend cap of one run |
| `framer_parallel_steps` | 3 | steps that may run at once |
| `framer_context_threshold_tokens` | 80,000 | lineage size above which it is summarised |

**Lineage summaries.** `ClaudeSummarizer` is the real `Summarizer`: one run with no tools at all, the caller's budget, and plain prose back. It is used before a step when a lineage passes the context threshold, and by `lambert.summarize_lineage`. A missing summary never fails a run.

**Cost.** A mid-sized PRD costs about $10 to $25 at the default caps. A run stops when it reaches `framer_run_budget_usd`.

## Status

`lambert-core` currently provides the file layer: the node schema and validation (every fault reported at once), a lossless front-matter editor that never disturbs a body or a hand edit, conflict-safe single-file and all-or-none multi-file writes, a log of tool writes, a Chicago-date clock and a settings type the host fills from its own config. It also computes the conflict graph among a goal's children (file and interface conflicts recomputed on every call, semantic conflicts read from the nodes) with the ways each is resolved, and plans the edits a resolution makes (reorder, merge, resolution node, accept, record semantic) without touching disk. Jobs and pull requests are linked to nodes by derivation (front matter, a `Node:` line in a job's plan, a matching plan doc, a job's PR) over a host-neutral `LinkSources` trait; no link is ever written to a file. Used by [Nostromo](https://github.com/thehammer/nostromo).
