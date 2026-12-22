---
node_id: demo.orphan
title: Orphan
grain: task
status: ready
parent_id: demo.missing
approach:
  summary: Do the Orphan work in one pass.
  commits_to: [one pass]
  touches: [src/o.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
done_when: The orphan exists.
created: 2026-12-03
updated: 2026-12-05
---
# Orphan

Plain body.
