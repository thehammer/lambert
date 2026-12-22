---
node_id: demo.client
title: Client
grain: task
status: ready
parent_id: demo
approach:
  summary: Do the Client work in one pass.
  commits_to: [one pass]
  touches: [src/probe.rs]
  interfaces:
    changes: []
    uses: []
  constraints_read: [demo]
  committed_at: 2026-12-05
done_when: The Client work is done.
mother_jobs: [job-fm, job-gone]
prs: ["owner/repo#7", "https://example.test/owner/repo/pull/9"]
plan_docs: [.claude/plans/client.md, .claude/plans/missing.md]
created: 2026-12-03
updated: 2026-12-05
---
# Client
