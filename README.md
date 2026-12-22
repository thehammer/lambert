# Lambert

Hierarchical planning and plan-repository system for Nostromo.

Lambert models every plan as a **node** in a tree. A PRD is a root node. Goals decompose into child nodes. Tasks are leaf nodes that execute directly as Mother jobs. The framer recursively decomposes goals until every leaf is trivially executable, detecting and resolving conflicts at each level.

## Crates

- **`lambert-core`** — node schema, validation, lossless front-matter editor, conflict-safe writes, transcript event store, tree, framer loop

## Status

Early development. Used by [Nostromo](https://github.com/thehammer/nostromo).
