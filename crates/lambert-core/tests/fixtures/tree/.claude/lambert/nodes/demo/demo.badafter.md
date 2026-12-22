---
node_id: demo.badafter
title: Bad after
grain: task
status: ready
parent_id: demo
after: [demo.server.api]
approach:
  summary: Do the Bad after work in one pass.
  commits_to: [one pass]
  touches: [src/b.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
done_when: The after is wrong.
created: 2026-12-03
updated: 2026-12-05
---
# Bad after

Plain body.
