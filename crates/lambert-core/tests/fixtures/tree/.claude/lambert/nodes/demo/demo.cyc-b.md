---
node_id: demo.cyc-b
title: Cycle B
grain: task
status: ready
parent_id: demo
after: [demo.cyc-a]
approach:
  summary: Do the Cycle B work in one pass.
  commits_to: [one pass]
  touches: [src/cb.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
done_when: B runs.
created: 2026-12-03
updated: 2026-12-05
---
# Cycle B

Plain body.
