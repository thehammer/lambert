---
# Demo widget: a hand-edited packaging node.
# Keep this comment: the operator wrote it.
node_id: demo-widget.packaging
title: Package the demo widget
grain: goal
status: framing # the operator flips this by hand
parent_id: demo-widget

# Unknown to the schema; must survive every edit.
x_demo_note: kept as is
x_hash_note: "a # inside quotes"
after:
  - demo-widget.assembly

blocked_on: []
created: 2026-12-01
updated: 2026-12-02 # touched by hand
---
# Packaging notes

A body with its own rule lines.

---

Last line has no trailing newline.