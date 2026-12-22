---
node_id: demo-widget.assembly
title: Assemble the demo widget
grain: goal
status: in-progress
parent_id: demo-widget
framer_mode: pick_and_record
approach:
  summary: Assemble in three stages, case first, then board, then label.
  commits_to: [case first, board second, label last]
  touches: [src/assembly/]
  interfaces:
    changes: [Assembler::run]
    uses: [CaseBuilder::build, Board::seat]
  constraints_read: [demo-widget, demo-widget.build-case]
  committed_at: 2026-12-06T09:15:30-06:00
  pick_reason:
    - question: Which stage goes first?
      chose: Case first
      rejected: [Board first]
      reason: The board cannot be seated until the case exists.
      at: 2026-12-06
    - question: Where does the label go?
      chose: Last
      rejected: [First, Middle]
      reason: A label applied early gets scuffed by the later stages.
      at: 2026-12-06T09:10:00-06:00
resolution:
  - with: demo-widget.paint
    kind: reorder
    conflict: file
    detail: Both stages edit the same jig file, so paint runs after assembly.
    at: 2026-12-07T14:00:00-06:00
    first: demo-widget.assembly
  - with: demo-widget.label
    kind: merge
    conflict: interface
    detail: Both stages change the same label holder.
    at: 2026-12-08
    node: demo-widget.assembly-label
    reason: One station handles both steps.
mother_jobs: [job-demo-1]
prs: [demo-org/demo-repo#12]
plan_docs: [plans/assembly.md]
created: 2026-12-03
updated: 2026-12-08
---
# Assemble the demo widget

Three stages, in order.
