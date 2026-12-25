---
node_id: demo.server.store
title: Store
grain: task
status: ready
parent_id: demo.server
approach:
  summary: Do the Store work in one pass.
  commits_to: [one pass]
  touches: [src/store.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
  pick_reason:
    - question: Which store engine?
      chose: sqlite
      rejected: [files]
      reason: One file, no server.
      at: 2026-12-06
done_when: The Store work is done.
created: 2026-12-03
updated: 2026-12-05
---
# Store
