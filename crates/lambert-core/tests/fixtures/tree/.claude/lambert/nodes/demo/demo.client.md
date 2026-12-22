---
node_id: demo.client
title: Client
grain: task
status: ready
parent_id: demo
approach:
  summary: Do the Client work in one pass.
  commits_to: [one pass]
  touches: [src/client.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
done_when: The client connects.
created: 2026-12-03
updated: 2026-12-05
---
# Client

**Open question:** which transport?
