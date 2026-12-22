---
node_id: demo.server.store
title: Server store
grain: task
status: ready
parent_id: demo.server
after: [demo.server.api]
approach:
  summary: Do the Server store work in one pass.
  commits_to: [one pass]
  touches: [src/store.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
done_when: The store persists a record.
created: 2026-12-03
updated: 2026-12-05
---
# Server store

Plain body.
