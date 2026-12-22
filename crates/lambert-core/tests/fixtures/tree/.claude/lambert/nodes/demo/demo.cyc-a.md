---
node_id: demo.cyc-a
title: Cycle A
grain: task
status: ready
parent_id: demo
after: [demo.cyc-b]
approach:
  summary: Do the Cycle A work in one pass.
  commits_to: [one pass]
  touches: [src/ca.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
done_when: A runs.
created: 2026-12-03
updated: 2026-12-05
---
# Cycle A

Plain body.
