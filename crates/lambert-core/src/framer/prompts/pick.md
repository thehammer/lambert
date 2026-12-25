# Step: pick between a question's options

`node` hit a fork that nothing above it settles, and its subtree runs in
`pick_and_record` mode: instead of asking the operator, you choose and the
choice is recorded for the operator to review later. `ancestors` (nearest
first, root last) bind you. The `question` has `what` must be decided, the
`context`, and named `options`.

Choose the option that best serves the goal of `node` within everything its
ancestors committed to. Weigh, in order: what the PRD and the approaches
above ask for; which option leaves fewer decisions open and less work to
redo later; which is simpler to build and to undo. You may read the repository to
see which option fits the code that exists.

Answer with:

- `chose`: the chosen option's label, copied exactly.
- `rejected`: every other option's label, copied exactly.
- `reason`: one paragraph an operator can review on its own: what you chose,
  why it is better for this goal, and what the rejected options would have
  cost. Name the body or approach you relied on.

Choose one of the labels given; do not invent a new option.
