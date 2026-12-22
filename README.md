# Lambert

Hierarchical planning and plan-repository system for Nostromo.

Lambert models every plan as a **node** in a tree. A PRD is a root node. Goals decompose into child nodes. Tasks are leaf nodes that execute directly as Mother jobs. The framer recursively decomposes goals until every leaf is trivially executable, detecting and resolving conflicts at each level.

## Crates

- **`lambert-core`** — node schema, validation, lossless front-matter editor, conflict-safe writes, transcript event store, tree, framer loop

## Status

`lambert-core` currently provides the file layer: the node schema and validation (every fault reported at once), a lossless front-matter editor that never disturbs a body or a hand edit, conflict-safe single-file and all-or-none multi-file writes, a log of tool writes, a Chicago-date clock and a settings type the host fills from its own config. It also computes the conflict graph among a goal's children (file and interface conflicts recomputed on every call, semantic conflicts read from the nodes) with the ways each is resolved, and plans the edits a resolution makes (reorder, merge, resolution node, accept, record semantic) without touching disk. Jobs and pull requests are linked to nodes by derivation (front matter, a `Node:` line in a job's plan, a matching plan doc, a job's PR) over a host-neutral `LinkSources` trait; no link is ever written to a file. Used by [Nostromo](https://github.com/thehammer/nostromo).
