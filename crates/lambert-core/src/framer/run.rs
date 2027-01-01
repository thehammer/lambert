//! The framer loop: for each node, assess it, repair it against the gate,
//! decompose it, resolve the conflicts among its new children, settle its
//! forks, and recurse, within a budget and a number of parallel steps.
//!
//! [`run_frame`] is deterministic Rust around [`FrameStepper`] calls; every
//! judgment is one call. It edits a [`Draft`] and appends events to the
//! session log; it writes no node file unless `apply_immediately`, and it
//! spawns nothing (the host drives the future). Storing the proposal and
//! notifying the operator belong to the frame operation (L9e).
//!
//! A run fails with one of these reasons (the `failure` of its result):
//! `budget_exhausted`, `gate_unsatisfied: <id>`, `unresolved_conflicts: <id>`,
//! `outside_subtree: <id>`, `write_conflict: <path>`, `step_failed: <id>: ..`
//! and a few infrastructure reasons (`unknown_target`, `view_failed`,
//! `event_log`, `draft_error`, `resolve_failed`, `apply_failed`, `fork_loop`).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::{json, Value};

use super::draft::{Draft, DraftError, DraftOp, SharedDraft};
use super::escalate::{settle_fork, EscalationCx, Fork, ForkOutcome};
use super::pressure::PressureHooks;
use super::proposal::{self, PickNote, ProposalError, ProposalParts};
use super::{
    AnsweredQuestion, ApproachDraft, Assessment, ChildDraft, ChildView, FailedJob, FrameInput,
    FrameStepper, NewNodeDraft, NodeView, ResolutionDraft, ResolveInput, SemanticDraft,
    SiblingView, Step, StepError,
};
use crate::approach;
use crate::clock::{rfc3339_central, today_central};
use crate::config::LambertSettings;
use crate::conflicts::{self, Conflict};
use crate::editor::YamlOut;
use crate::engine::{set_updated_today, Engine, EngineError};
use crate::events::schema::{EventRef, EventType};
use crate::events::summarize::Summarizer;
use crate::gate::{self, MAX_ESTIMATED_LINES, MAX_PRODUCTION_FILES};
use crate::history::HistoryEntry;
use crate::links::link_all;
use crate::resolve::{self, NewNode, ResolutionPlan, ResolveKind, ResolveRequest};
use crate::scan::has_open_question;
use crate::schema::{
    Approach, ConflictKind, Grain, Interfaces, Lineage, Node, Question, QuestionOption, Stamp,
    Status,
};
use crate::sources::{JobState, LinkSources};
use crate::status::{self, FrameRunState};
use crate::validate::{is_kebab, is_node_id};
use crate::write::{sha256_hex, Changeset, FileOp, KeyEdit};

/// A task that fails the gate is asked again twice with the failures, then
/// once more with [`DECOMPOSE_FEEDBACK`]; the next failure ends the run.
const GATE_FAILURES_ALLOWED: u32 = 3;
const DECOMPOSE_FEEDBACK: &str = "decompose this node";
/// Rounds of `resolve` before a level with unresolved conflicts fails the run.
const RESOLVE_ROUNDS: usize = 3;
/// Forks one node may settle before the run gives up on it.
const FORKS_PER_NODE: u32 = 4;
/// The writer named in history for what `apply_immediately` writes.
const WRITER: &str = "framer";

// ---------------------------------------------------------------------------
// The seam for lineage (L9f) and the run's inputs and result
// ---------------------------------------------------------------------------

/// The seam the lineage slice fills: what the loop asks before it starts and
/// before each step.
#[async_trait]
pub trait RunHooks: Send + Sync {
    /// Called once before the first step. The epoch is what every node the
    /// run creates carries in its `lineage`.
    async fn at_start(&self, cx: &RunContext, draft: &SharedDraft) -> u32;
    /// Called alongside every step. A returned summary becomes
    /// `history_summary` on later inputs for that node's subtree.
    async fn before_step(&self, cx: &RunContext, node_id: &str) -> Option<String>;
    /// What the hooks skipped or degraded on, for the run record.
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

/// No lineage behaviour: the root's current epoch, and no summaries.
pub struct NoHooks;

#[async_trait]
impl RunHooks for NoHooks {
    async fn at_start(&self, cx: &RunContext, draft: &SharedDraft) -> u32 {
        let root = {
            let d = lock(draft);
            d.tree()
                .root_of(d.target())
                .map(|f| f.node.node_id.clone())
                .unwrap_or_else(|| d.target().to_string())
        };
        cx.engine.events().current_epoch(&root).unwrap_or(0)
    }

    async fn before_step(&self, _cx: &RunContext, _node_id: &str) -> Option<String> {
        None
    }
}

/// The hooks a run uses: the requirements check and context-pressure
/// summaries of [`PressureHooks`].
pub fn default_hooks(
    summarizer: Option<Arc<dyn Summarizer>>,
    settings: &LambertSettings,
) -> Arc<dyn RunHooks> {
    Arc::new(PressureHooks::new(summarizer, settings.clone()))
}

/// Everything one run needs. Time is the engine's clock.
pub struct RunContext {
    pub engine: Arc<Engine>,
    pub sources: Arc<dyn LinkSources + Send + Sync>,
    pub stepper: Arc<dyn FrameStepper>,
    pub hooks: Arc<dyn RunHooks>,
    pub settings: LambertSettings,
    pub run_id: String,
    pub session_id: String,
    pub target: String,
    /// Levels to frame; `None` means all.
    pub depth: Option<u32>,
    pub apply_immediately: bool,
    pub by: String,
}

/// How a run ended. Storing the proposal and notifying are the caller's.
pub struct RunResult {
    /// `Proposed`, `NeedsOperator`, `Applied` or `Failed`.
    pub state: FrameRunState,
    pub failure: Option<String>,
    /// `None` only when the run failed before a draft could be built.
    pub draft: Option<Draft>,
    pub parts: ProposalParts,
    pub cost_usd: f64,
    /// What the hooks degraded on, e.g. `lineage_summary_skipped: ..`.
    pub warnings: Vec<String>,
}

/// Run the framer on `cx.target`.
pub async fn run_frame(cx: RunContext) -> RunResult {
    let (draft, epoch) = match start(&cx).await {
        Ok(started) => started,
        Err(failure) => {
            return RunResult {
                state: FrameRunState::Failed,
                failure: Some(failure),
                draft: None,
                parts: ProposalParts::default(),
                cost_usd: 0.0,
                warnings: Vec::new(),
            }
        }
    };
    let run = Run {
        cx: &cx,
        draft,
        epoch,
        cost: Mutex::new(0.0),
        next_question_id: AtomicU32::new(0),
        summaries: Mutex::new(HashMap::new()),
        collected: Mutex::new(Collected::default()),
        written: Mutex::new(HashMap::new()),
        level_turn: futures::lock::Mutex::new(()),
    };
    let outcome = run.drive().await;
    run.finish(outcome)
}

async fn start(cx: &RunContext) -> Res<(SharedDraft, u32)> {
    let view = cx
        .engine
        .read_view(&*cx.sources)
        .map_err(|e| format!("view_failed: {e}"))?;
    let draft = Draft::from_view(&view, &cx.target).map_err(|e| match e {
        DraftError::UnknownTarget(id) => format!("unknown_target: {id}"),
        other => draft_failure(other),
    })?;
    let draft: SharedDraft = Arc::new(Mutex::new(draft));
    let epoch = cx.hooks.at_start(cx, &draft).await;
    Ok((draft, epoch))
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

/// A failure reason, as it appears on the result.
type Failure = String;
type Res<T> = Result<T, Failure>;

/// What the run gathers for the proposal.
#[derive(Default)]
struct Collected {
    /// Goals whose children's conflicts the proposal reports, read from the
    /// finished draft so a later resolution is reflected.
    levels: BTreeSet<String>,
    questions: Vec<Question>,
    picks: Vec<PickNote>,
    replaced: Vec<String>,
}

/// A node still to frame, with the levels left including its own.
type Queued = (String, Option<u32>);

struct Run<'a> {
    cx: &'a RunContext,
    draft: SharedDraft,
    epoch: u32,
    cost: Mutex<f64>,
    next_question_id: AtomicU32,
    /// Lineage summaries, by the node whose subtree they cover.
    summaries: Mutex<HashMap<String, String>>,
    collected: Mutex<Collected>,
    /// How many of each node's ops are already written (`apply_immediately`).
    written: Mutex<HashMap<String, usize>>,
    /// One level of siblings is re-settled at a time.
    level_turn: futures::lock::Mutex<()>,
}

/// What one node's framing accumulates.
#[derive(Default)]
struct NodeState {
    answers: Vec<AnsweredQuestion>,
    feedback: Vec<String>,
    /// Gate or shape failures so far.
    failures: u32,
    forks: u32,
    /// A fork was surfaced: the node is blocked on the operator.
    surfaced: bool,
    /// Nodes this framing created or edited, for `apply_immediately`.
    touched: BTreeSet<String>,
}

/// What a node's framing produced for the loop.
#[derive(Default)]
struct Framed {
    /// New task children, whose status is computed once the level is settled.
    new_tasks: Vec<String>,
    /// Whether the node's children still to frame are queued: not for a node
    /// blocked on a question.
    recurse: bool,
}

impl Run<'_> {
    /// Frame the queue until it is empty or a node fails the run.
    async fn drive(&self) -> Res<()> {
        let limit = self.cx.settings.framer_parallel_steps.max(1);
        let mut queue: VecDeque<Queued> = VecDeque::from([(self.cx.target.clone(), self.cx.depth)]);
        let mut running: FuturesUnordered<BoxFuture<'_, Res<Vec<Queued>>>> =
            FuturesUnordered::new();
        loop {
            while running.len() < limit {
                let Some((id, depth_left)) = queue.pop_front() else {
                    break;
                };
                running.push(Box::pin(self.frame(id, depth_left)));
            }
            match running.next().await {
                None => return Ok(()),
                Some(next) => queue.extend(next?),
            }
        }
    }

    fn finish(self, outcome: Res<()>) -> RunResult {
        let cost_usd = *lock(&self.cost);
        let collected = std::mem::take(&mut *lock(&self.collected));
        let draft = lock(&self.draft).clone();
        let conflicts = collected
            .levels
            .iter()
            .flat_map(|level| conflicts::conflicts(draft.tree(), level).conflicts)
            .collect();
        let (state, failure) = match outcome {
            Err(failure) => (FrameRunState::Failed, Some(failure)),
            Ok(()) if !collected.questions.is_empty() => (FrameRunState::NeedsOperator, None),
            Ok(()) if self.cx.apply_immediately => (FrameRunState::Applied, None),
            Ok(()) => (FrameRunState::Proposed, None),
        };
        RunResult {
            state,
            failure,
            draft: Some(draft),
            parts: ProposalParts {
                conflicts,
                questions: collected.questions,
                picks: collected.picks,
                replaced: collected.replaced,
                cost_usd,
            },
            cost_usd,
            warnings: self.cx.hooks.warnings(),
        }
    }

    // -- one node -----------------------------------------------------------

    async fn frame(&self, node_id: String, depth_left: Option<u32>) -> Res<Vec<Queued>> {
        let mut st = NodeState::default();
        st.touched.insert(node_id.clone());
        let framed = loop {
            let input = self.frame_input(&node_id, depth_left, &st)?;
            let assessment = self
                .step(&node_id, self.cx.stepper.frame_node(input))
                .await?;
            match assessment {
                Assessment::Task {
                    approach,
                    done_when,
                } => match self.commit_task(&node_id, &approach, &done_when, &mut st)? {
                    Ok(()) => break Framed::default(),
                    Err(problems) => self.repair(&mut st, &node_id, problems)?,
                },
                Assessment::Decompose {
                    approach,
                    children,
                    semantic_conflicts,
                } => {
                    let decomposed = self
                        .decompose(&node_id, approach, &children, &semantic_conflicts, &mut st)
                        .await?;
                    match decomposed {
                        Ok(framed) => break framed,
                        Err(problems) => self.repair(&mut st, &node_id, problems)?,
                    }
                }
                Assessment::Fork {
                    what,
                    context,
                    options,
                } => {
                    let fork = Fork {
                        what,
                        context,
                        options,
                    };
                    if self.settle(&node_id, fork, &mut st).await? {
                        st.surfaced = true;
                        break Framed::default();
                    }
                }
            }
        };
        // A new task or a decomposed goal can collide with its siblings.
        if !st.surfaced {
            self.settle_parent_level(&node_id, &mut st).await?;
        }
        self.complete(&node_id, depth_left, framed, st)
    }

    /// The level is settled: compute statuses, queue the children still to
    /// frame, and with `apply_immediately` write what this node did.
    fn complete(
        &self,
        node_id: &str,
        depth_left: Option<u32>,
        framed: Framed,
        mut st: NodeState,
    ) -> Res<Vec<Queued>> {
        self.sync_statuses(node_id, &framed.new_tasks, &mut st)?;
        let next = match depth_left {
            Some(d) if d <= 1 => Vec::new(),
            _ if !framed.recurse => Vec::new(),
            other => {
                let below = other.map(|d| d - 1);
                self.draft(|d| {
                    live_children(d, node_id)
                        .into_iter()
                        .filter(|n| n.status == Status::Framing)
                        .map(|n| (n.node_id.clone(), below))
                        .collect()
                })
            }
        };
        if self.cx.apply_immediately {
            self.apply(&st)?;
        }
        Ok(next)
    }

    /// Write what this framing did to every node it touched: a node's first
    /// write is all its ops so far, a later one only the ops since.
    fn apply(&self, st: &NodeState) -> Res<()> {
        let now = self.now();
        self.draft_try(|d| {
            for id in &st.touched {
                let ops = d.ops_for(id).len();
                let written = lock(&self.written).get(id).copied().unwrap_or(0);
                if ops == written {
                    continue;
                }
                if written == 0 {
                    proposal::apply_node(&self.cx.engine, &*self.cx.sources, d, id, now)
                        .map_err(|e| write_failure(&e.to_string(), &e))?;
                } else {
                    self.apply_later(d, id, written, now)?;
                }
                lock(&self.written).insert(id.clone(), ops);
            }
            Ok(())
        })
    }

    /// Write the edits made to an already written node since `from`, against
    /// the file as it is now.
    fn apply_later(&self, d: &Draft, id: &str, from: usize, now: DateTime<Utc>) -> Res<()> {
        let mut edits: Vec<KeyEdit> = Vec::new();
        for op in d.ops_for(id).into_iter().skip(from) {
            if let DraftOp::Edit { edits: more, .. } = op {
                for edit in more {
                    edits.retain(|e| edit_key(e) != edit_key(edit));
                    edits.push(edit.clone());
                }
            }
        }
        let Some(file) = d.tree().node(id) else {
            return Ok(());
        };
        let bytes = std::fs::read(&file.path)
            .map_err(|e| format!("apply_failed: {}: {e}", file.path.display()))?;
        let keys: Vec<&str> = edits.iter().map(edit_key).collect();
        let entry = HistoryEntry::new(
            now,
            id,
            WRITER,
            format!("edited by the framer: {}", keys.join(", ")),
        );
        let mut changeset = Changeset {
            ops: vec![FileOp::Edit {
                path: file.path.clone(),
                read_sha256: sha256_hex(&bytes),
                edits,
            }],
        };
        set_updated_today(&mut changeset, now);
        self.cx
            .engine
            .write::<EngineError, _>(&*self.cx.sources, |_| Ok((changeset, vec![entry])))
            .map(|_| ())
            .map_err(|e| match e {
                EngineError::WriteConflict { path } => {
                    format!("write_conflict: {}", path.display())
                }
                other => format!("apply_failed: {other}"),
            })
    }

    // -- steps --------------------------------------------------------------

    /// One stepper call, alongside `before_step`, its cost added to the run.
    async fn step<T>(
        &self,
        node_id: &str,
        call: impl Future<Output = Result<Step<T>, StepError>>,
    ) -> Res<T> {
        match self.around(node_id, call).await {
            Ok(step) => {
                self.charge(step.cost_usd)?;
                Ok(step.value)
            }
            Err(e) => Err(step_failed(node_id, &e)),
        }
    }

    /// Run `call` together with the hooks' `before_step`, keeping its summary.
    async fn around<T>(&self, node_id: &str, call: impl Future<Output = T>) -> T {
        let (out, summary) = futures::join!(call, self.cx.hooks.before_step(self.cx, node_id));
        if let Some(summary) = summary {
            lock(&self.summaries).insert(node_id.to_string(), summary);
        }
        out
    }

    fn charge(&self, cost_usd: f64) -> Res<()> {
        let mut total = lock(&self.cost);
        if cost_usd.is_finite() && cost_usd > 0.0 {
            *total += cost_usd;
        }
        if *total > self.cx.settings.framer_run_budget_usd {
            return Err("budget_exhausted".into());
        }
        Ok(())
    }

    /// A failed gate or shape check: send the problems back, or give up.
    fn repair(&self, st: &mut NodeState, node_id: &str, problems: Vec<String>) -> Res<()> {
        st.failures += 1;
        if st.failures > GATE_FAILURES_ALLOWED {
            return Err(format!("gate_unsatisfied: {node_id}"));
        }
        st.feedback.extend(problems);
        if st.failures == GATE_FAILURES_ALLOWED {
            st.feedback.push(DECOMPOSE_FEEDBACK.to_string());
        }
        Ok(())
    }

    // -- the input ----------------------------------------------------------

    fn frame_input(
        &self,
        node_id: &str,
        depth_left: Option<u32>,
        st: &NodeState,
    ) -> Res<FrameInput> {
        let history_summary = {
            let summaries = lock(&self.summaries);
            self.draft(|d| {
                std::iter::once(node_id.to_string())
                    .chain(d.ancestors(node_id).iter().map(|n| n.node_id.clone()))
                    .find_map(|id| summaries.get(&id).cloned())
            })
        };
        self.draft_try(|d| {
            let node = d
                .node(node_id)
                .ok_or_else(|| format!("draft_error: unknown node {node_id}"))?;
            let sibling_conflicts = node
                .parent_id
                .as_deref()
                .map(|p| conflicts::conflicts(d.tree(), p).conflicts)
                .unwrap_or_default();
            Ok(FrameInput {
                node: node_view(d, node),
                ancestors: d
                    .ancestors(node_id)
                    .into_iter()
                    .map(|n| node_view(d, n))
                    .collect(),
                siblings: d
                    .siblings(node_id)
                    .into_iter()
                    .filter(|n| n.status != Status::Abandoned)
                    .map(sibling_view)
                    .collect(),
                sibling_conflicts,
                existing_children: live_children(d, node_id)
                    .into_iter()
                    .map(|n| ChildView {
                        id: n.node_id.clone(),
                        title: n.title.clone(),
                        status: n.status,
                        keepable: is_started(n.status),
                    })
                    .collect(),
                failed_jobs: self.failed_jobs(d, node),
                answers: st.answers.clone(),
                feedback: st.feedback.clone(),
                max_production_files: MAX_PRODUCTION_FILES,
                max_estimated_lines: MAX_ESTIMATED_LINES,
                may_fork: true,
                depth_left,
                history_summary,
            })
        })
    }

    /// The latest linked job of a task, when it failed.
    fn failed_jobs(&self, d: &Draft, node: &Node) -> Vec<FailedJob> {
        if node.grain != Grain::Task {
            return Vec::new();
        }
        let links = link_all(d.tree(), &*self.cx.sources, self.cx.engine.root());
        status::latest_job(&links, &node.node_id)
            .filter(|job| job.state == JobState::Failed)
            .map(|job| FailedJob {
                id: job.id.clone(),
                failure_reason: match &job.facts {
                    Some(facts) => format!("the job \"{}\" failed", facts.title),
                    None => "the job failed".to_string(),
                },
            })
            .into_iter()
            .collect()
    }

    // -- a task -------------------------------------------------------------

    /// Commit `approach` and `done_when` as the node's own, if the node would
    /// then pass the gate; otherwise say what fails and change nothing.
    fn commit_task(
        &self,
        node_id: &str,
        approach: &ApproachDraft,
        done_when: &str,
        st: &mut NodeState,
    ) -> Res<Result<(), Vec<String>>> {
        let now = self.now();
        let committed = self.draft_try(|d| {
            let node = d
                .node(node_id)
                .ok_or_else(|| format!("draft_error: unknown node {node_id}"))?;
            let stored = stored_approach(
                approach,
                node.approach.as_ref(),
                constraints_of(d, node_id),
                now,
            );
            let kids: Vec<&str> = live_children(d, node_id)
                .into_iter()
                .map(|n| n.node_id.as_str())
                .collect();
            if !kids.is_empty() {
                return Ok(Err(vec![format!(
                    "{node_id} has children ({}); decompose it instead of making it a task",
                    kids.join(", ")
                )]));
            }
            let mut would_be = node.clone();
            would_be.grain = Grain::Task;
            would_be.approach = Some(stored.clone());
            would_be.done_when = Some(done_when.to_string());
            let report = gate::check(&would_be, has_open_question(d.body(node_id).unwrap_or("")));
            let problems = task_problems(&report, None);
            if !problems.is_empty() {
                return Ok(Err(problems));
            }
            let mut edits = Vec::new();
            if node.grain != Grain::Task {
                edits.push(KeyEdit::Set("grain".into(), YamlOut::str("task")));
            }
            edits.push(KeyEdit::Set("approach".into(), approach::to_yaml(&stored)));
            edits.push(KeyEdit::Set("done_when".into(), YamlOut::str(done_when)));
            d.edit(node_id, edits).map_err(draft_failure)?;
            Ok(Ok(()))
        })?;
        if committed.is_ok() {
            self.approach_committed(node_id, approach)?;
            st.touched.insert(node_id.to_string());
        }
        Ok(committed)
    }

    // -- a decomposition ----------------------------------------------------

    /// Check, commit and settle a decomposition; or, when it is wrong, say
    /// what and change nothing.
    async fn decompose(
        &self,
        node_id: &str,
        approach: Option<ApproachDraft>,
        children: &[ChildDraft],
        semantics: &[SemanticDraft],
        st: &mut NodeState,
    ) -> Res<Result<Framed, Vec<String>>> {
        let plan = self.draft(|d| self.plan_decompose(d, node_id, approach, children, semantics));
        let plan = match plan {
            Ok(plan) => plan,
            Err(problems) => return Ok(Err(problems)),
        };
        let level = self.commit_decompose(node_id, plan, st)?;
        self.announce_conflicts(
            node_id,
            |c| c.between.iter().any(|id| level.new_ids.contains(id)),
            |c| level.detail_of(c),
        )?;
        self.resolve_level(node_id, st).await?;
        Ok(Ok(Framed {
            new_tasks: level.new_tasks,
            recurse: true,
        }))
    }

    /// Check a decomposition against the draft and work out what it changes.
    /// Nothing is changed; a bad one comes back as problems for the step.
    fn plan_decompose(
        &self,
        d: &Draft,
        node_id: &str,
        goal_approach: Option<ApproachDraft>,
        drafts: &[ChildDraft],
        semantics: &[SemanticDraft],
    ) -> Result<DecomposePlan, Vec<String>> {
        let now = self.now();
        let mut problems = Vec::new();
        if drafts.is_empty() {
            problems.push("decompose needs at least one child".to_string());
        }
        let existing = live_children(d, node_id);
        let new_suffixes: HashSet<&str> = drafts
            .iter()
            .filter(|c| c.keep.is_none())
            .map(|c| c.suffix.as_str())
            .collect();
        // A sibling suffix or an existing id, as an id.
        let to_id = |name: &str| {
            if new_suffixes.contains(name) {
                format!("{node_id}.{name}")
            } else {
                name.to_string()
            }
        };

        let kept = children_kept(node_id, &existing, drafts, &mut problems);
        let node_edits = goal_edits(d, node_id, goal_approach.as_ref(), now, &mut problems);

        // The siblings a new child reads: the kept and new ones with an approach.
        let mut sibling_approaches: Vec<String> = existing
            .iter()
            .filter(|n| kept.contains(&n.node_id) && n.approach.is_some())
            .map(|n| n.node_id.clone())
            .collect();
        sibling_approaches.extend(
            drafts
                .iter()
                .filter(|c| c.keep.is_none() && c.approach.is_some())
                .map(|c| format!("{node_id}.{}", c.suffix)),
        );

        let mut new_children = Vec::new();
        // The children in the order the step listed them.
        let mut listed = Vec::new();
        let mut seen = HashSet::new();
        for c in drafts {
            if let Some(k) = &c.keep {
                listed.push(k.clone());
                continue;
            }
            let id = format!("{node_id}.{}", c.suffix);
            if let Some(problem) = unusable_child_id(d, c, &id, &mut seen) {
                problems.push(problem);
                continue;
            }
            let after = c.after.iter().map(|a| to_id(a)).collect();
            match new_child(d, node_id, c, &id, after, &sibling_approaches, now) {
                Ok(child) => {
                    listed.push(id);
                    new_children.push(child);
                }
                Err(found) => problems.extend(found),
            }
        }

        let replaced = children_replaced(node_id, &existing, &kept, drafts, &mut problems);

        let mut children: Vec<String> = Vec::new();
        for id in listed.into_iter().chain(kept) {
            if !children.contains(&id) {
                children.push(id);
            }
        }
        let semantics = semantics_recorded(node_id, semantics, &children, to_id, &mut problems);

        if problems.is_empty() {
            Ok(DecomposePlan {
                node_edits,
                goal_approach,
                new_children,
                replaced,
                children,
                semantics,
            })
        } else {
            Err(problems)
        }
    }

    /// Make a checked decomposition: events, the new children, replacements,
    /// recorded semantic conflicts.
    fn commit_decompose(
        &self,
        node_id: &str,
        plan: DecomposePlan,
        st: &mut NodeState,
    ) -> Res<Level> {
        self.draft_try(|d| {
            if !plan.node_edits.is_empty() {
                d.edit(node_id, plan.node_edits.clone())
                    .map_err(draft_failure)?;
            }
            self.abandon_replaced(d, &plan.replaced, st)?;
            for new in &plan.new_children {
                self.create_node(d, new.node.clone(), &new.body)?;
                st.touched.insert(new.node.node_id.clone());
            }
            Ok(())
        })?;
        self.append(
            EventType::NodeDecomposed,
            json!({ "node_id": node_id, "child_ids": plan.children }),
        )?;
        if let Some(a) = &plan.goal_approach {
            self.approach_committed(node_id, a)?;
        }
        for new in &plan.new_children {
            if let Some(a) = &new.approach {
                self.approach_committed(&new.node.node_id, a)?;
            }
        }

        let mut semantic_details = HashMap::new();
        for (a, b, detail) in &plan.semantics {
            semantic_details.insert(pair(a, b), detail.clone());
            self.record_semantic(node_id, a, b, st)?;
        }
        Ok(Level {
            new_ids: plan
                .new_children
                .iter()
                .map(|n| n.node.node_id.clone())
                .collect(),
            new_tasks: plan
                .new_children
                .iter()
                .filter(|n| n.node.grain == Grain::Task)
                .map(|n| n.node.node_id.clone())
                .collect(),
            semantic_details,
        })
    }

    /// Abandon each `(old, superseded_by)` pair.
    fn abandon_replaced(
        &self,
        d: &mut Draft,
        replaced: &[(String, String)],
        st: &mut NodeState,
    ) -> Res<()> {
        for (old, by) in replaced {
            let edits = vec![
                KeyEdit::Set("status".into(), YamlOut::str("abandoned")),
                KeyEdit::Set("superseded_by".into(), YamlOut::str(by.as_str())),
            ];
            d.edit(old, edits).map_err(draft_failure)?;
            st.touched.insert(old.clone());
            lock(&self.collected).replaced.push(old.clone());
        }
        Ok(())
    }

    /// Record the framer's semantic conflict between two children.
    fn record_semantic(&self, node_id: &str, a: &str, b: &str, st: &mut NodeState) -> Res<()> {
        let now = self.now();
        let request = ResolveRequest {
            between: [a.to_string(), b.to_string()],
            kind: ResolveKind::RecordSemantic,
            conflict: Some(ConflictKind::Semantic),
            first: None,
            reason: None,
            detail: None,
            new_node: None,
        };
        self.draft_try(|d| {
            let planned = resolve::plan(d.tree(), now, node_id, &request)
                .map_err(|e| format!("resolve_failed: {e}"))?;
            self.apply_plan(d, planned, st).map(|_| ())
        })
    }

    /// Create a node with the lineage of its own `NodeCreated` event.
    fn create_node(&self, d: &mut Draft, mut node: Node, body: &str) -> Res<()> {
        let event = self.append(
            EventType::NodeCreated,
            json!({
                "node_id": node.node_id,
                "parent_id": node.parent_id,
                "grain": node.grain,
                "title": node.title,
            }),
        )?;
        node.lineage = Some(Lineage {
            session_id: self.cx.session_id.clone(),
            event_index: event.event_index,
            epoch: self.epoch,
        });
        let id = node.node_id.clone();
        d.create(&id, node, body).map_err(draft_failure)
    }

    /// Apply a resolution plan to the draft: its nodes and its edits.
    fn apply_plan(
        &self,
        d: &mut Draft,
        plan: ResolutionPlan,
        st: &mut NodeState,
    ) -> Res<Vec<ConflictKind>> {
        for (id, node, body) in plan.creates {
            self.create_node(d, node, &body)?;
            st.touched.insert(id);
        }
        for (id, edits) in plan.edits {
            d.edit(&id, edits).map_err(draft_failure)?;
            st.touched.insert(id);
        }
        Ok(plan.resolved)
    }

    // -- conflicts ----------------------------------------------------------

    /// A new task or goal can collide with its siblings' work, which settles
    /// the level above it again. Only siblings inside the subtree can change.
    async fn settle_parent_level(&self, node_id: &str, st: &mut NodeState) -> Res<()> {
        let parent = self.draft(|d| {
            d.node(node_id)
                .and_then(|n| n.parent_id.clone())
                .filter(|p| d.subtree().contains(p))
        });
        let Some(parent) = parent else {
            return Ok(());
        };
        let _turn = self.level_turn.lock().await;
        self.announce_conflicts(
            &parent,
            |c| c.resolution.is_none(),
            |c| serde_json::to_value(&c.detail).unwrap_or(Value::Null),
        )?;
        self.resolve_level(&parent, st).await
    }

    /// Append `ConflictDetected` for each conflict among the node's children
    /// that `wanted` picks.
    fn announce_conflicts(
        &self,
        node_id: &str,
        wanted: impl Fn(&Conflict) -> bool,
        detail: impl Fn(&Conflict) -> Value,
    ) -> Res<()> {
        for c in self.conflicts_of(node_id).iter().filter(|c| wanted(c)) {
            self.append(
                EventType::ConflictDetected,
                json!({
                    "node_a": c.between[0],
                    "node_b": c.between[1],
                    "kind": c.kind,
                    "detail": detail(c),
                }),
            )?;
        }
        Ok(())
    }

    /// Resolve the level's unresolved conflicts, up to three rounds; the
    /// framer never frames below a level that still has one.
    async fn resolve_level(&self, node_id: &str, st: &mut NodeState) -> Res<()> {
        for _ in 0..RESOLVE_ROUNDS {
            let unresolved = self.unresolved_of(node_id);
            if unresolved.is_empty() {
                break;
            }
            let input = self.draft_try(|d| {
                let parent = d
                    .node(node_id)
                    .ok_or_else(|| format!("draft_error: unknown node {node_id}"))?;
                Ok(ResolveInput {
                    parent: node_view(d, parent),
                    ancestors: d
                        .ancestors(node_id)
                        .into_iter()
                        .map(|n| node_view(d, n))
                        .collect(),
                    children: live_children(d, node_id)
                        .into_iter()
                        .map(sibling_view)
                        .collect(),
                    unresolved,
                })
            })?;
            let resolutions = self.step(node_id, self.cx.stepper.resolve(input)).await?;
            for resolution in resolutions {
                self.apply_resolution(node_id, resolution, st)?;
            }
        }
        if !self.unresolved_of(node_id).is_empty() {
            return Err(format!("unresolved_conflicts: {node_id}"));
        }
        lock(&self.collected).levels.insert(node_id.to_string());
        Ok(())
    }

    /// One `ResolutionDraft`: its commits first, then the resolution. A
    /// resolution the rules refuse is skipped, so the next round asks again;
    /// so is one that gives a task an approach it could not be committed with.
    fn apply_resolution(&self, node_id: &str, r: ResolutionDraft, st: &mut NodeState) -> Res<()> {
        let now = self.now();
        if !self.draft(|d| tasks_would_pass(d, node_id, &r, now)) {
            return Ok(());
        }
        for commit in &r.commit {
            // Only the pair commits: a commit elsewhere could reopen a level
            // that is already settled.
            let outside = self.draft(|d| !d.subtree().contains(&commit.node_id));
            if outside {
                return Err(format!("outside_subtree: {}", commit.node_id));
            }
            if !r.between.contains(&commit.node_id) {
                continue;
            }
            self.draft_try(|d| {
                let prior = d.node(&commit.node_id).and_then(|n| n.approach.clone());
                let stored = stored_approach(
                    &commit.approach,
                    prior.as_ref(),
                    constraints_of(d, &commit.node_id),
                    now,
                );
                let edit = KeyEdit::Set("approach".into(), approach::to_yaml(&stored));
                d.edit(&commit.node_id, vec![edit]).map_err(draft_failure)
            })?;
            st.touched.insert(commit.node_id.clone());
            self.approach_committed(&commit.node_id, &commit.approach)?;
        }
        let request = ResolveRequest {
            between: r.between.clone(),
            kind: r.kind,
            conflict: r.conflict,
            first: r.first.clone(),
            reason: r.reason.clone(),
            detail: None,
            new_node: None,
        };
        let resolved = self.draft_try(|d| {
            let new_node = r
                .new_node
                .as_ref()
                .map(|n| resolution_node(d, node_id, n, now));
            let request = ResolveRequest {
                new_node,
                ..request
            };
            match resolve::plan(d.tree(), now, node_id, &request) {
                Ok(planned) => self.apply_plan(d, planned, st).map(Some),
                Err(_) => Ok(None),
            }
        })?;
        for conflict in resolved.unwrap_or_default() {
            let mut payload = json!({
                "between": r.between,
                "kind": r.kind,
                "conflict": conflict,
            });
            if let Some(reason) = &r.reason {
                payload["detail"] = Value::from(reason.as_str());
            }
            self.append(EventType::ConflictResolved, payload)?;
        }
        Ok(())
    }

    fn conflicts_of(&self, node_id: &str) -> Vec<Conflict> {
        self.draft(|d| conflicts::conflicts(d.tree(), node_id).conflicts)
    }

    fn unresolved_of(&self, node_id: &str) -> Vec<Conflict> {
        let mut all = self.conflicts_of(node_id);
        all.retain(|c| c.resolution.is_none());
        all
    }

    // -- forks --------------------------------------------------------------

    /// Settle a fork. `true` when it was surfaced: the node is blocked on the
    /// question and its framing ends. Otherwise the answer or pick is added
    /// to the node's inputs and the node is assessed again.
    async fn settle(&self, node_id: &str, fork: Fork, st: &mut NodeState) -> Res<bool> {
        st.forks += 1;
        if st.forks > FORKS_PER_NODE {
            return Err(format!("fork_loop: {node_id}"));
        }
        let cx = EscalationCx {
            stepper: &*self.cx.stepper,
            draft: &self.draft,
            events: self.cx.engine.events(),
            session_id: &self.cx.session_id,
            epoch: self.epoch,
            now: self.now(),
            next_question_id: &self.next_question_id,
        };
        let outcome = self
            .around(node_id, settle_fork(&cx, node_id, fork.clone()))
            .await
            .map_err(|e| step_failed(node_id, &e))?;
        let asked = |n: usize| Question {
            question_id: format!("{node_id}#{n}"),
            what: fork.what.clone(),
            context: fork.context.clone(),
            options: fork
                .options
                .iter()
                .map(|o| QuestionOption {
                    label: o.label.clone(),
                    summary: o.summary.clone(),
                })
                .collect(),
            escalated_from: Some(node_id.to_string()),
            escalated_at: None,
        };
        match outcome {
            ForkOutcome::Picked {
                chose,
                reason,
                cost_usd,
                ..
            } => {
                self.charge(cost_usd)?;
                let note = self.draft(|d| {
                    let pick = d
                        .node(node_id)
                        .and_then(|n| n.approach.as_ref())
                        .and_then(|a| a.pick_reason.last().cloned());
                    PickNote {
                        node_id: node_id.to_string(),
                        question: fork.what.clone(),
                        chose: chose.clone(),
                        rejected: pick.map(|p| p.rejected).unwrap_or_default(),
                        reason: reason.clone(),
                    }
                });
                lock(&self.collected).picks.push(note);
                st.answers.push(AnsweredQuestion {
                    question: asked(st.answers.len() + 1),
                    answer: format!("{chose}: {reason}"),
                });
                Ok(false)
            }
            ForkOutcome::Answered {
                by,
                label,
                reason,
                cost_usd,
                ..
            } => {
                self.charge(cost_usd)?;
                st.answers.push(AnsweredQuestion {
                    question: asked(st.answers.len() + 1),
                    answer: format!("{label}: {reason} (answered by {by})"),
                });
                Ok(false)
            }
            ForkOutcome::Surfaced { question, cost_usd } => {
                self.charge(cost_usd)?;
                lock(&self.collected).questions.push(question);
                Ok(true)
            }
        }
    }

    // -- statuses -----------------------------------------------------------

    /// Give the node, its new tasks and (in a proposal) its ancestors within
    /// the subtree the status the tree computes for them.
    fn sync_statuses(&self, node_id: &str, new_tasks: &[String], st: &mut NodeState) -> Res<()> {
        self.draft_try(|d| {
            let mut ids: Vec<String> = vec![node_id.to_string()];
            ids.extend(new_tasks.iter().cloned());
            if !self.cx.apply_immediately {
                ids.extend(d.ancestors(node_id).into_iter().map(|n| n.node_id.clone()));
            }
            let links = link_all(d.tree(), &*self.cx.sources, self.cx.engine.root());
            let computed = status::compute(d.tree(), &links, &HashMap::new());
            ids.retain(|id| d.subtree().contains(id));
            for id in ids {
                let Some(now) = computed.node(&id).map(|c| c.status) else {
                    continue;
                };
                if d.node(&id).is_some_and(|n| n.status != now) {
                    let name = serde_json::to_value(now)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_default();
                    d.edit(&id, vec![KeyEdit::Set("status".into(), YamlOut::str(name))])
                        .map_err(draft_failure)?;
                    st.touched.insert(id);
                }
            }
            Ok(())
        })
    }

    // -- small helpers ------------------------------------------------------

    fn draft<R>(&self, f: impl FnOnce(&mut Draft) -> R) -> R {
        f(&mut lock(&self.draft))
    }

    /// [`draft`](Self::draft) for a closure that can fail the run, which also
    /// pins the closure's error type.
    fn draft_try<R>(&self, f: impl FnOnce(&mut Draft) -> Res<R>) -> Res<R> {
        self.draft(f)
    }

    fn now(&self) -> DateTime<Utc> {
        self.cx.engine.clock().now()
    }

    fn append(&self, kind: EventType, payload: Value) -> Res<EventRef> {
        self.cx
            .engine
            .events()
            .append(&self.cx.session_id, kind, payload, self.now())
            .map_err(|e| format!("event_log: {e}"))
    }

    fn approach_committed(&self, node_id: &str, a: &ApproachDraft) -> Res<()> {
        self.append(
            EventType::ApproachCommitted,
            json!({
                "node_id": node_id,
                "summary": a.summary,
                "commits_to": a.commits_to,
            }),
        )
        .map(|_| ())
    }
}

// ---------------------------------------------------------------------------
// Decomposition plans
// ---------------------------------------------------------------------------

/// A new child, ready to create.
struct NewChild {
    /// Without its lineage, which comes from its `NodeCreated` event.
    node: Node,
    body: String,
    approach: Option<ApproachDraft>,
}

/// A checked decomposition, ready to commit.
struct DecomposePlan {
    node_edits: Vec<KeyEdit>,
    goal_approach: Option<ApproachDraft>,
    new_children: Vec<NewChild>,
    /// `(old, superseded_by)`.
    replaced: Vec<(String, String)>,
    /// Children after the decomposition: new, kept and always-kept.
    children: Vec<String>,
    /// Recorded semantic conflicts: both sides and the framer's detail.
    semantics: Vec<(String, String, String)>,
}

/// What a committed decomposition leaves for the steps that follow.
struct Level {
    new_ids: BTreeSet<String>,
    new_tasks: Vec<String>,
    semantic_details: HashMap<(String, String), String>,
}

impl Level {
    /// The `detail` of a conflict's event: the framer's own words for a
    /// semantic one it recorded, else the computed detail.
    fn detail_of(&self, c: &Conflict) -> Value {
        let [a, b] = &c.between;
        match self.semantic_details.get(&pair(a, b)) {
            Some(text) if c.kind == ConflictKind::Semantic => Value::from(text.as_str()),
            _ => serde_json::to_value(&c.detail).unwrap_or(Value::Null),
        }
    }
}

fn pair(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

// ---------------------------------------------------------------------------
// Checking a decomposition
// ---------------------------------------------------------------------------

/// The children of `node_id` that are not abandoned.
fn live_children<'d>(d: &'d Draft, node_id: &str) -> Vec<&'d Node> {
    d.children(node_id)
        .into_iter()
        .filter(|n| n.status != Status::Abandoned)
        .collect()
}

/// The children that exist after the decomposition: the ones it keeps, then
/// the started ones it does not mention, which are always kept.
fn children_kept(
    node_id: &str,
    existing: &[&Node],
    drafts: &[ChildDraft],
    problems: &mut Vec<String>,
) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for k in drafts.iter().filter_map(|c| c.keep.as_ref()) {
        if existing.iter().any(|n| n.node_id == *k) && !kept.contains(k) {
            kept.push(k.clone());
        } else {
            problems.push(format!("keep {k}: not an existing child of {node_id}"));
        }
    }
    for n in existing {
        if is_started(n.status) && !kept.contains(&n.node_id) {
            kept.push(n.node_id.clone());
        }
    }
    kept
}

/// The edits that make `node_id` a goal with the step's approach.
fn goal_edits(
    d: &Draft,
    node_id: &str,
    approach: Option<&ApproachDraft>,
    now: DateTime<Utc>,
    problems: &mut Vec<String>,
) -> Vec<KeyEdit> {
    let node = d.node(node_id);
    let mut edits = Vec::new();
    if node.is_some_and(|n| n.grain == Grain::Task) {
        edits.push(KeyEdit::Set("grain".into(), YamlOut::str("goal")));
        edits.push(KeyEdit::Remove("done_when".into()));
    }
    if let Some(a) = approach {
        if a.summary.trim().is_empty() {
            problems.push("the goal's approach summary is empty".to_string());
        }
        let prior = node.and_then(|n| n.approach.as_ref());
        let stored = stored_approach(a, prior, constraints_of(d, node_id), now);
        edits.push(KeyEdit::Set("approach".into(), approach::to_yaml(&stored)));
    }
    edits
}

/// Why a new child cannot have `id`, when it cannot.
fn unusable_child_id(
    d: &Draft,
    c: &ChildDraft,
    id: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let label = format!("child {}", c.suffix);
    if !is_kebab(&c.suffix) || !is_node_id(id) {
        return Some(format!("{label}: the suffix must be kebab-case"));
    }
    if !seen.insert(id.to_string()) || d.node(id).is_some() {
        return Some(format!("{label}: {id} already exists or is repeated"));
    }
    None
}

/// A new child as the draft will hold it, or what is wrong with it. A task
/// must pass the gate as it stands.
fn new_child(
    d: &Draft,
    parent: &str,
    c: &ChildDraft,
    id: &str,
    after: Vec<String>,
    sibling_approaches: &[String],
    now: DateTime<Utc>,
) -> Result<NewChild, Vec<String>> {
    let label = format!("child {}", c.suffix);
    let siblings: Vec<String> = sibling_approaches
        .iter()
        .filter(|s| *s != id)
        .cloned()
        .collect();
    let approach = c
        .approach
        .as_ref()
        .map(|a| stored_approach(a, None, constraints_under(d, parent, &siblings), now));
    let today = today_central(now);
    let node = Node {
        node_id: id.to_string(),
        title: c.title.clone(),
        grain: c.grain,
        status: if c.grain == Grain::Task {
            Status::Ready
        } else {
            Status::Framing
        },
        parent_id: Some(parent.to_string()),
        after,
        blocked_on: Vec::new(),
        blocked_reason: None,
        approach,
        done_when: c.done_when.clone(),
        conflicts_with: Vec::new(),
        resolution: Vec::new(),
        framer_mode: None,
        lineage: None,
        superseded_by: None,
        mother_jobs: Vec::new(),
        prs: Vec::new(),
        plan_docs: Vec::new(),
        priority: None,
        tags: Vec::new(),
        created: today,
        updated: today,
    };
    if c.grain == Grain::Task {
        let report = gate::check(&node, has_open_question(&c.body));
        let problems = task_problems(&report, Some(&label));
        if !problems.is_empty() {
            return Err(problems);
        }
    } else if c
        .approach
        .as_ref()
        .is_some_and(|a| a.summary.trim().is_empty())
    {
        return Err(vec![format!("{label}: the approach summary is empty")]);
    }
    Ok(NewChild {
        node,
        body: c.body.clone(),
        approach: c.approach.clone(),
    })
}

/// The existing children that do not survive, each with what supersedes it:
/// the child that names it in `replaces`, else the parent.
fn children_replaced(
    node_id: &str,
    existing: &[&Node],
    kept: &[String],
    drafts: &[ChildDraft],
    problems: &mut Vec<String>,
) -> Vec<(String, String)> {
    for r in drafts.iter().flat_map(|c| &c.replaces) {
        let replaceable = existing
            .iter()
            .any(|n| n.node_id == *r && !is_started(n.status));
        if !replaceable || kept.contains(r) {
            problems.push(format!(
                "replaces {r}: not a replaceable child of {node_id}"
            ));
        }
    }
    existing
        .iter()
        .filter(|n| !kept.contains(&n.node_id))
        .map(|n| {
            let by = drafts
                .iter()
                .find(|c| c.replaces.contains(&n.node_id))
                .map_or_else(
                    || node_id.to_string(),
                    |c| format!("{node_id}.{}", c.suffix),
                );
            (n.node_id.clone(), by)
        })
        .collect()
}

/// The semantic conflicts to record, as `(a, b, detail)` over ids; each side
/// must be a different child.
fn semantics_recorded(
    node_id: &str,
    semantics: &[SemanticDraft],
    children: &[String],
    to_id: impl Fn(&str) -> String,
    problems: &mut Vec<String>,
) -> Vec<(String, String, String)> {
    let mut recorded = Vec::new();
    for s in semantics {
        let (a, b) = (to_id(&s.a), to_id(&s.b));
        if a == b || !children.contains(&a) || !children.contains(&b) {
            problems.push(format!(
                "semantic conflict {} / {}: both must be children of {node_id}",
                s.a, s.b
            ));
        } else {
            recorded.push((a, b, s.detail.clone()));
        }
    }
    recorded
}

// ---------------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------------

/// A failed `apply_node`: a write conflict names the file.
fn write_failure(detail: &str, e: &ProposalError) -> Failure {
    match e {
        ProposalError::WriteConflict { path } => format!("write_conflict: {}", path.display()),
        _ => format!("apply_failed: {detail}"),
    }
}

fn edit_key(edit: &KeyEdit) -> &str {
    match edit {
        KeyEdit::Set(k, _) | KeyEdit::Remove(k) => k,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_started(status: Status) -> bool {
    matches!(status, Status::Done | Status::InProgress)
}

fn step_failed(node_id: &str, e: &StepError) -> Failure {
    format!("step_failed: {node_id}: {e}")
}

fn draft_failure(e: DraftError) -> Failure {
    match e {
        DraftError::OutsideSubtree(_) => e.to_string(),
        other => format!("draft_error: {other}"),
    }
}

/// Whether every task the resolution commits an approach to, or creates,
/// passes the gate with an estimate. A commit outside the subtree is left for
/// the caller to fail on.
fn tasks_would_pass(d: &Draft, parent: &str, r: &ResolutionDraft, now: DateTime<Utc>) -> bool {
    let commits = r
        .commit
        .iter()
        .filter(|c| r.between.contains(&c.node_id) && d.subtree().contains(&c.node_id));
    for commit in commits {
        let Some(node) = d.node(&commit.node_id).filter(|n| n.grain == Grain::Task) else {
            continue;
        };
        let mut would_be = node.clone();
        would_be.approach = Some(stored_approach(
            &commit.approach,
            node.approach.as_ref(),
            constraints_of(d, &commit.node_id),
            now,
        ));
        let body = d.body(&commit.node_id).unwrap_or("");
        let report = gate::check(&would_be, has_open_question(body));
        if !task_problems(&report, None).is_empty() {
            return false;
        }
    }
    // The resolution rules run the gate on a new task; only the estimate is
    // the framer's own demand.
    r.new_node
        .as_ref()
        .filter(|n| n.grain == Grain::Task)
        .and_then(|n| resolution_node(d, parent, n, now).approach)
        .is_none_or(|a| a.estimated_lines > 0)
}

/// Why the framer may not commit the task `report` judged: its failed gate
/// tests, and a missing estimate, which only a hand-made task may have.
fn task_problems(report: &gate::GateReport, child: Option<&str>) -> Vec<String> {
    let mut problems = gate_problems(report, child);
    if !report.warnings.is_empty() {
        let prefix = child.map(|c| format!("{c}: ")).unwrap_or_default();
        problems.push(format!(
            "{prefix}approach.estimated_lines is 0; a task must give an estimate"
        ));
    }
    problems
}

/// The gate's failed tests, as feedback lines.
fn gate_problems(report: &gate::GateReport, child: Option<&str>) -> Vec<String> {
    let prefix = child.map(|c| format!("{c}: ")).unwrap_or_default();
    report
        .tests
        .iter()
        .filter(|t| !t.ok)
        .map(|t| format!("{prefix}gate {}: {}", t.test, t.detail))
        .collect()
}

fn node_view(d: &Draft, n: &Node) -> NodeView {
    NodeView {
        id: n.node_id.clone(),
        title: n.title.clone(),
        grain: n.grain,
        status: n.status,
        body: d.body(&n.node_id).unwrap_or_default().to_string(),
        approach: n.approach.clone(),
    }
}

fn sibling_view(n: &Node) -> SiblingView {
    SiblingView {
        id: n.node_id.clone(),
        title: n.title.clone(),
        grain: n.grain,
        status: n.status,
        approach: n.approach.clone(),
    }
}

/// A node a resolution creates: an id under `parent`, an approach that
/// reads the live siblings'.
fn resolution_node(d: &Draft, parent: &str, n: &NewNodeDraft, now: DateTime<Utc>) -> NewNode {
    let prefix = format!("{parent}.");
    let id = if n.node_id.starts_with(&prefix) {
        n.node_id.clone()
    } else {
        format!("{prefix}{}", n.node_id)
    };
    let siblings: Vec<String> = live_children(d, parent)
        .into_iter()
        .filter(|c| c.approach.is_some())
        .map(|c| c.node_id.clone())
        .collect();
    NewNode {
        node_id: id,
        title: n.title.clone(),
        grain: n.grain,
        body: n.body.clone(),
        approach: n
            .approach
            .as_ref()
            .map(|a| stored_approach(a, None, constraints_under(d, parent, &siblings), now)),
        done_when: n.done_when.clone(),
    }
}

/// An approach as stored: the step's draft, stamped now, with the picks the
/// node already records.
fn stored_approach(
    a: &ApproachDraft,
    prior: Option<&Approach>,
    constraints_read: Vec<String>,
    now: DateTime<Utc>,
) -> Approach {
    Approach {
        summary: a.summary.clone(),
        commits_to: a.commits_to.clone(),
        touches: a.touches.clone(),
        interfaces: Interfaces {
            changes: a.interfaces.changes.clone(),
            uses: a.interfaces.uses.clone(),
            creates: a.interfaces.creates.clone(),
        },
        constraints_read,
        committed_at: Stamp::At(
            DateTime::parse_from_rfc3339(&rfc3339_central(now))
                .expect("rfc3339_central is RFC 3339"),
        ),
        pick_reason: prior.map(|p| p.pick_reason.clone()).unwrap_or_default(),
        estimated_lines: a.estimated_lines,
    }
}

/// What an existing node reads: its ancestors' and live siblings' approaches.
fn constraints_of(d: &Draft, id: &str) -> Vec<String> {
    let siblings = d
        .siblings(id)
        .into_iter()
        .filter(|n| n.status != Status::Abandoned);
    d.ancestors(id)
        .into_iter()
        .chain(siblings)
        .filter(|n| n.approach.is_some())
        .map(|n| n.node_id.clone())
        .collect()
}

/// What a new child of `parent` reads: the parent chain's approaches and the
/// sibling ids given.
fn constraints_under(d: &Draft, parent: &str, siblings: &[String]) -> Vec<String> {
    d.node(parent)
        .into_iter()
        .chain(d.ancestors(parent))
        .filter(|n| n.approach.is_some())
        .map(|n| n.node_id.clone())
        .chain(siblings.iter().cloned())
        .collect()
}

/// The host spawns the run future, so it must be `Send`.
#[cfg(test)]
#[allow(dead_code)]
fn run_frame_is_send(cx: RunContext) {
    fn assert_send<T: Send>(_: T) {}
    assert_send(run_frame(cx));
}
