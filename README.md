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

## Backfill

`lambert.backfill` turns PRDs that have no front matter into unframed root nodes, in three steps. **Propose** (`{}`) is read-only: it returns the front matter it would give each file, with the evidence for every value, and lists files that already have front matter under `skipped`. Review it. **Apply** (`{ "apply": true, "overrides": { "<node_id>": { "<field>": <value> } } }`) writes the proposals plus your overrides by prepending a front-matter block, and returns a `backfill_id`. **Undo** (`{ "undo": "<backfill_id>" }`) restores the exact prior bytes of every file the backfill wrote, and leaves alone any file edited since. The undo data lives under `<state_dir>/backfills/<id>/` and is written before the first file is touched.

Propose and apply accept `open_phrases`, a list of extra lower-case phrases that count as "decisions open" in a PRD's Status line. Deployment-specific wording belongs there, passed by the operator at run time; the crate hard-codes none. Never run apply on real files without a reviewed proposal.

## Status

`lambert-core` currently provides the file layer: the node schema and validation (every fault reported at once), a lossless front-matter editor that never disturbs a body or a hand edit, conflict-safe single-file and all-or-none multi-file writes, a log of tool writes, a Chicago-date clock and a settings type the host fills from its own config. It also computes the conflict graph among a goal's children (file and interface conflicts recomputed on every call, semantic conflicts read from the nodes) with the ways each is resolved, and plans the edits a resolution makes (reorder, merge, resolution node, accept, record semantic) without touching disk. Jobs and pull requests are linked to nodes by derivation (front matter, a `Node:` line in a job's plan, a matching plan doc, a job's PR) over a host-neutral `LinkSources` trait; no link is ever written to a file. Used by [Nostromo](https://github.com/thehammer/nostromo).
