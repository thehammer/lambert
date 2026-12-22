---
node_id: demo.server.api
title: Server API
grain: task
status: ready
parent_id: demo.server
approach:
  summary: Do the Server API work in one pass.
  commits_to: [one pass]
  touches: [src/api.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
done_when: The API answers every route.
created: 2026-12-03
updated: 2026-12-05
---
# Server API

Plain body.
