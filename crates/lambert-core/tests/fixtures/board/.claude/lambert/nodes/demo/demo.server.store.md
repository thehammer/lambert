---
node_id: demo.server.store
title: Store
grain: task
status: ready
parent_id: demo.server
approach:
  summary: Do the Store work in one pass.
  commits_to: [one pass]
  touches: [src/probe.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
done_when: The Store work is done.
plan_docs: [.claude/plans/shared-b.md]
created: 2026-12-03
updated: 2026-12-05
---
# Store
