# Step: frame one node

Decide what `node` is: a **task** it can be as it stands, a goal to
**decompose** into children, or a **fork** you cannot settle. Answer with
exactly one of the three `kind`s.

## The input

- `node`: the node to frame, with its `body` (for a root, the PRD) and any
  approach it already has.
- `ancestors`: nearest first, root last, bodies and approaches included. They
  bind you.
- `siblings` and `sibling_conflicts`: the node's siblings, their committed
  approaches, and the conflicts already found among them.
- `existing_children`: children the node already has, when this is a reframe.
- `failed_jobs`: jobs that already tried this node and failed, with why.
- `answers`: questions already put to a parent framer, the operator or a pick
  step, with their answers.
- `feedback`: why the loop refused your previous answer for this node.
- `max_production_files`: the most production files a task may touch (test files excluded).
- `max_estimated_lines`: the most estimated lines a task may change across all production files.
- `may_fork`: whether you may answer with a fork.
- `depth_left`: how many levels the run will still frame below this one
  (`null` means all). It does not change how you frame this node.
- `history_summary`: when present, a summary of what earlier runs decided
  about this subtree.

## Choosing

1. **Task** when the node passes the gate honestly: one behaviour, one agent
   session, at most `max_production_files` production files, estimated changes
   at most `max_estimated_lines` lines (production files only; test files do
   not count toward either limit), nothing left to find out. Return `approach`
   (with `summary`, `commits_to`, `touches`, `interfaces`, `estimated_lines`)
   and `done_when`. Read the files you list in `touches` first.
   - `interfaces` holds three lists of names: `creates` is a name this task
     makes that does not exist yet, `changes` is an existing name it alters,
     and `uses` is a name it needs from elsewhere.
   - List ALL files you will touch in `touches`, including test files.
   - `estimated_lines`: estimate total lines added + removed across production
     files only (exclude test files). Be conservative — round up. A task must
     give an estimate above 0; only a goal's approach may answer 0.
2. **Decompose** when it cannot. Return `children`, and an `approach` for the
   node itself when it makes a decision its children must share (otherwise
   `null`). Each child has:
   - `suffix`: a short kebab-case segment; the child's id is the node's id,
     a dot, and the suffix. It must not repeat an existing child's id.
   - `title` and `body`: the body is the child's whole brief.
   - `grain`: `task` or `goal`. A `task` child carries its `approach` and
     `done_when` and must pass the gate by itself. A `goal` child may carry
     an approach and is framed later on its own.
   - `after`: the children that must finish first: a new sibling by its
     suffix, an existing or kept child by its full id, nothing outside this
     decomposition. Order only what truly depends on something else.
   - `keep` and `replaces`: for a reframe; see below.
   Prefer the fewest children that each finish in one agent session. Two
   children must not touch the same file or change a name the other uses
   unless one is `after` the other; if they must, expect to resolve it.
   List in `semantic_conflicts` any two new children (`a`, `b` by suffix,
   `detail` saying why) whose approaches cannot both be true as written. The
   loop records them and asks for a resolution.
3. **Fork** when the node hinges on a decision nothing above settles (see
   the rules above; never when `may_fork` is `false`). Return `what` (one line
   naming the decision), `context` (why the input does not settle it) and at
   least two `options`, each with a short, distinct `label` and a one-line
   `summary`. Labels are matched exactly later, so keep them plain (`push`,
   `poll`). Fork only on what decides this node; one question per fork.

## Reframing

When `existing_children` is not empty, this is a reframe: answer `decompose`
(or `fork`), never `task`, because a node with children cannot be a task. Only
this subtree changes, and work already started is never thrown away:

- A child with `keepable: true` is done or in progress. Keep it: list it as a
  child with `keep` set to its id (set `suffix` to the last segment of its id,
  `title` to its title, `grain` to `goal` and `body` to `""`; they are not
  used). It is kept even if you leave it out.
- Any other child may be kept the same way, or replaced. Name each existing
  child a new child takes over in that new child's `replaces`. An existing
  child you neither keep nor name in `replaces` is abandoned and superseded by
  this node.
- A node with `failed_jobs` failed as a task. Read why. It may stay a task
  with a new approach that avoids the failure, or become a goal whose children
  do. Do not return the approach that already failed.

## Feedback, answers and history

- `feedback` lists, oldest first, every reason the loop refused an earlier
  answer for this node: gate tests it failed, an id already in use, a
  `replaces` that names a started child. Repair whatever still applies and
  keep the rest of your answer. If it says "decompose this node", decompose
  it.
- `answers` are settled. Treat each as part of the PRD: build on it, and
  never fork again on a question it answers.
- `history_summary`, when present, tells you what was decided before and why.
  Do not undo an earlier decision without a reason the input gives you.
