---
node_id: demo.app.core
title: Stops in the core
grain: task
status: ready
parent_id: demo.app
approach:
  summary: Hold the stops.
  commits_to: []
  touches: ["core/src/stop.rs"]
  interfaces:
    creates: ["RouteStop"]
    changes: []
    uses: []
  constraints_read: []
  committed_at: 2026-12-05
done_when: The screen shows it.
created: 2026-12-03
updated: 2026-12-05
---
# Stops in the core
