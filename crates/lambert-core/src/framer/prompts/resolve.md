# Step: resolve conflicts among a goal's children

`parent` is a goal; `children` are its children with their approaches;
`unresolved` lists every conflict among them that has no resolution yet;
`ancestors` bind you as always. Return `{"resolutions": [...]}` so that every
conflict in `unresolved` is resolved. Nothing below this goal is framed until
every one is.

## Each resolution

- `between`: the two child ids, copied exactly from the conflict, in the same
  order.
- `conflict`: `null` to settle every kind of conflict between the pair at
  once, which is the usual case: give one resolution per pair. Set it to a
  kind (`file`, `interface` or `semantic`) only when one pair's conflicts need
  different resolutions, such as `accept` for a harmless file overlap and
  `reorder` for an interface conflict between the same two children.
- `kind`: one of the four resolutions below.

## The four resolutions

- **`reorder`**: one child runs first, the other waits for it. Set `first` to
  the id that runs first. Use it when the second can be planned against the
  first's result, as when one adds a name the other then uses. Not allowed
  when either child is already started, or when it would make a cycle in
  `after`, so follow the direction the work really depends on.
- **`merge`**: the two become one new node; both originals are abandoned and
  superseded by it. Set `new_node` with `node_id` (the parent's id, a dot, a
  new kebab-case segment), `title`, `grain`, `body`, and for a task its
  `approach` and `done_when`. A merged task must pass the gate, and this input
  does not give the file limit, so merge two tasks only when the merged task
  touches no more files than the larger of the two and still does one thing.
  Not allowed when either child is started.
- **`resolution_node`**: a new sibling settles the shared ground first ("add
  the field, nothing else"), and both children wait for it. Set `new_node` as
  for `merge`. Use it when both children need the same change and neither
  should own it.
- **`accept`**: the collision is harmless, for example two tasks adding
  separate entries to the same list. Allowed **only** for a `file` conflict,
  and it needs a `reason` that says why the edits cannot interfere. Never
  accept an `interface` or `semantic` conflict. When in doubt, reorder.

`record_semantic` is not a resolution: use it only to record a semantic
conflict between two children that `unresolved` does not list and that you are
sure of, with the `reason` saying why both cannot be true.

## Semantic conflicts: both sides commit first

A semantic conflict can only be resolved once **both** children have a
committed approach. For each side whose `approach` is `null`, put an approach
in `commit` (`node_id` and `approach`, an approach as in any other step) on the
same resolution, written so it does not contradict the other side or so the
reorder or merge you choose makes sense. Commit only for the two children of
that resolution, only for a side with no approach, and never for a child that
is in progress or done. An approach you commit is bound by the ancestors,
declares its `interfaces` like any other, and for a task must pass the gate.

Choose the resolution that keeps the plan simplest and the children
independent. Prefer `reorder` over a new node, and a new node over `merge`
when the merged node would no longer pass the gate.
