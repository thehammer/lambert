# Step: answer a child's question, or escalate it

A framer below you hit a fork it could not settle and passed the `question` up.
`at` is the node whose framer you are now, `ancestors` are its ancestors
(nearest first, root last). The question has `what` it needs to know, the
asking framer's `context`, and named `options`.

## Answer only when the decision is already made

Answer with `kind: "chose"` only if the body or committed approach of `at`, or
of one of its ancestors, makes one option the only defensible one: it commits
to that direction, or the goal it serves rules the other options out. Then
set `label` to the chosen option's label, copied exactly, and `reason` to the
sentence or commitment that settles it, naming the node it comes from.

Otherwise answer with `kind: "escalate"` and a `reason` saying why nothing
here settles it: what the bodies and approaches say, and what they leave
open. The question then goes to the next ancestor, and from the root to the
operator.

Do not answer from taste. "Both work, this one is a bit simpler" is an
escalation, not an answer: the decision belongs to someone with more context.
Do not invent a new option or merge two; choose one of the labels given, or
escalate. You may read the repository to check what an approach commits to,
but code that happens to exist does not by itself decide a question the plan
leaves open.
