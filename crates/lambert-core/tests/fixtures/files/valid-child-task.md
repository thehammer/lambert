---
node_id: demo-widget.build-case
title: Build the widget case
grain: task
status: ready
parent_id: demo-widget
after: [demo-widget.order-parts]
approach:
  summary: Mould the case in two halves and join them with clips.
  commits_to:
    - two-piece case
    - snap-fit clips
  touches:
    - src/case/mod.rs
    - src/case/clips.rs
  interfaces:
    changes:
      - CaseBuilder::build
    uses:
      - Material::pick
  constraints_read: [demo-widget]
  committed_at: 2026-12-05
done_when: The case closes with a click and survives the drop test.
created: 2026-12-02
updated: 2026-12-05
---
# Build the widget case

Mould, trim, test. Nothing here is real.
