---
node_id: demo.alerts.notice
title: Late notice
grain: task
status: ready
parent_id: demo.alerts
approach:
  summary: Tell the customer a delivery is late.
  commits_to: []
  touches: ["core/src/notice.rs"]
  interfaces:
    creates: ["DeliveryWindow"]
    changes: []
    uses: []
  constraints_read: []
  committed_at: 2026-12-05
done_when: The screen shows it.
created: 2026-12-03
updated: 2026-12-05
---
# Late notice
