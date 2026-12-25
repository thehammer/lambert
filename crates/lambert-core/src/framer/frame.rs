//! The `lambert.frame` operation: validate a request and start a run, or apply
//! a stored proposal.
//!
//! [`FrameEngine::frame`] is synchronous. For a new run it checks the request
//! and the tree, saves a `running` [`RunRecord`] and **returns the run's
//! future** inside [`FrameOutcome::Started`] along with the reply; it never
//! polls the stepper, so the host answers at once and then spawns the future.
//! The crate spawns nothing itself. The future appends the session's events,
//! drives [`run_frame`], stores the proposal or the end state on the record,
//! and tells the host through the [`FrameNotifier`] port, exactly once.
//!
//! `{ node_id, apply }` writes a stored proposal ([`proposal::apply`]) and
//! calls no stepper.
//!
//! Reframing a failed task is the loop's work (it hands the failed job to the
//! stepper and keeps `pick_reason`, links and started children); what this
//! module adds is the history `reason` on the reframed node, which names the
//! job that failed.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError};

use futures::future::BoxFuture;
use futures::FutureExt;
use serde_json::{json, Value};

use super::draft::{Draft, DraftOp};
use super::proposal::{self, ProposalError, ProposalParts};
use super::run::{default_hooks, run_frame, RunContext, RunHooks, RunResult};
use super::{FrameNotifier, FrameStepper, RunNotice};
use crate::config::LambertSettings;
use crate::engine::{Engine, View};
use crate::events::schema::EventType;
use crate::events::summarize::Summarizer;
use crate::history::HistoryEntry;
use crate::ops::{target, ToolError};
use crate::runs::RunRecord;
use crate::schema::{Grain, Status};
use crate::sources::{JobState, LinkSources};
use crate::status::{latest_job, FrameRunState};
use crate::write::KeyEdit;

/// The writer named in history for what a run writes.
const WRITER: &str = "framer";

/// What `lambert.frame` yields.
pub enum FrameOutcome {
    /// A run was started. `reply` is the answer to give at once; the host
    /// spawns `run`, which finishes when the run ends and its notice is sent.
    Started {
        reply: Value,
        run: BoxFuture<'static, ()>,
    },
    /// The call finished without a run (an applied proposal).
    Done(Value),
}

/// The `lambert.frame` operation over one engine.
pub struct FrameEngine {
    engine: Arc<Engine>,
    stepper: Option<Arc<dyn FrameStepper>>,
    notifier: Arc<dyn FrameNotifier>,
    hooks: Arc<dyn RunHooks>,
    settings: LambertSettings,
    /// Held from the overlap check to the saved record, so two calls cannot
    /// both pass the check.
    start_gate: Mutex<()>,
}

impl FrameEngine {
    pub fn new(
        engine: Arc<Engine>,
        stepper: Option<Arc<dyn FrameStepper>>,
        notifier: Arc<dyn FrameNotifier>,
        summarizer: Option<Arc<dyn Summarizer>>,
        settings: LambertSettings,
    ) -> FrameEngine {
        FrameEngine {
            engine,
            stepper,
            notifier,
            hooks: default_hooks(summarizer, &settings),
            settings,
            start_gate: Mutex::new(()),
        }
    }

    /// Run `lambert.frame` with `args` for the caller `by`. The host has
    /// already checked availability and that the caller may write. `tag`
    /// reaches the notifier with the run's notice.
    pub fn frame(
        &self,
        sources: Arc<dyn LinkSources + Send + Sync>,
        args: &Value,
        by: &str,
        tag: Option<&str>,
    ) -> Result<FrameOutcome, ToolError> {
        match Request::parse(args)? {
            Request::Apply {
                node_id,
                proposal_id,
            } => self.apply(&*sources, &node_id, &proposal_id, by),
            Request::Start {
                node_id,
                depth,
                apply_immediately,
            } => self.start(sources, &node_id, depth, apply_immediately, by, tag),
        }
    }

    fn apply(
        &self,
        sources: &dyn LinkSources,
        node_id: &str,
        proposal_id: &str,
        by: &str,
    ) -> Result<FrameOutcome, ToolError> {
        let view = self.engine.read_view(sources)?;
        target(&view, node_id)?;
        let record = self
            .engine
            .runs()
            .load(proposal_id)
            .map_err(|e| ToolError::new("io_error", e.to_string()))?
            .filter(|r| r.node_id == node_id)
            .ok_or_else(|| {
                ToolError::new(
                    "invalid_args",
                    format!("no proposal {proposal_id} for {node_id}"),
                )
            })?;
        proposal::apply(&self.engine, sources, self.engine.runs(), &record, by)
            .map_err(tool_error)?;
        Ok(FrameOutcome::Done(
            json!({ "run_id": record.run_id, "state": FrameRunState::Applied }),
        ))
    }

    fn start(
        &self,
        sources: Arc<dyn LinkSources + Send + Sync>,
        node_id: &str,
        depth: Depth,
        apply_immediately: bool,
        by: &str,
        tag: Option<&str>,
    ) -> Result<FrameOutcome, ToolError> {
        let _gate = self
            .start_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let view = self.engine.read_view(&*sources)?;
        self.check_startable(&view, node_id)?;
        let Some(stepper) = self.stepper.clone() else {
            return Err(ToolError::new(
                "not_supported",
                "no framer stepper is configured",
            ));
        };
        let draft = Draft::from_view(&view, node_id)
            .map_err(|e| ToolError::new("internal", format!("{e:?}")))?;

        let events = self.engine.events();
        let now = self.engine.clock().now();
        let run_id = uuid::Uuid::new_v4().to_string();
        let mut record = RunRecord::new(&run_id, node_id, node_id, now, by);
        record.depth = depth.json();
        record.apply_immediately = apply_immediately;
        record.session_id = Some(events.start_session());
        record.subtree_sha256 = draft.subtree_sha256().clone();
        record.subtree_ids = draft.subtree().iter().cloned().collect();
        record.tag = tag.map(str::to_string);
        self.engine
            .runs()
            .save(&record)
            .map_err(|e| ToolError::new("io_error", e.to_string()))?;

        let job = RunJob {
            engine: self.engine.clone(),
            sources,
            stepper,
            notifier: self.notifier.clone(),
            hooks: self.hooks.clone(),
            settings: self.settings.clone(),
            depth: depth.levels(),
            failed_jobs: failed_tasks(&view, node_id),
            record,
            ended_logged: false,
            notified: false,
        };
        Ok(FrameOutcome::Started {
            reply: json!({ "run_id": run_id, "state": FrameRunState::Running }),
            run: Box::pin(job.execute()),
        })
    }

    /// The refusals before a run starts, in order: `not_found`,
    /// `already_done`, `job_active`, `frame_run_active`.
    fn check_startable(&self, view: &View, node_id: &str) -> Result<(), ToolError> {
        let file = target(view, node_id)?;
        // Done as declared in the file, or as computed from its jobs.
        let computed = view.computed().node(node_id).map(|c| c.status);
        let status = if file.node.status == Status::Done {
            Status::Done
        } else {
            computed.unwrap_or(file.node.status)
        };
        if status == Status::Done {
            return Err(ToolError::new(
                "already_done",
                format!("{node_id} is done; there is nothing to frame"),
            ));
        }
        if file.node.grain == Grain::Task {
            let live = view.links().node(node_id).and_then(|links| {
                links.jobs.iter().find(|job| {
                    matches!(
                        job.state,
                        JobState::Queued | JobState::Ready | JobState::Running | JobState::Awaiting
                    )
                })
            });
            if let Some(job) = live {
                return Err(ToolError::new(
                    "job_active",
                    format!("{node_id} has a live job, {}", job.id),
                )
                .with("job_id", job.id.as_str()));
            }
        }
        if let Some(other) = self.engine.runs().active_overlapping(node_id, view.tree()) {
            return Err(ToolError::new(
                "frame_run_active",
                format!(
                    "run {} is in progress on {}, which overlaps {node_id}",
                    other.run_id, other.node_id
                ),
            )
            .with("run_id", other.run_id.as_str()));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The request
// ---------------------------------------------------------------------------

/// Levels to frame.
#[derive(Debug, Clone, Copy)]
enum Depth {
    Levels(u32),
    All,
}

impl Depth {
    fn json(self) -> Value {
        match self {
            Depth::Levels(n) => json!(n),
            Depth::All => json!("all"),
        }
    }

    /// The loop's form: `None` means all.
    fn levels(self) -> Option<u32> {
        match self {
            Depth::Levels(n) => Some(n),
            Depth::All => None,
        }
    }
}

enum Request {
    Start {
        node_id: String,
        depth: Depth,
        apply_immediately: bool,
    },
    Apply {
        node_id: String,
        proposal_id: String,
    },
}

impl Request {
    fn parse(args: &Value) -> Result<Request, ToolError> {
        let obj = args
            .as_object()
            .ok_or_else(|| invalid("arguments must be an object"))?;
        if let Some(key) = obj
            .keys()
            .find(|k| !["node_id", "depth", "apply", "apply_immediately"].contains(&k.as_str()))
        {
            return Err(invalid(format!("unknown argument `{key}`")).with("key", key.as_str()));
        }
        let node_id = obj
            .get("node_id")
            .ok_or_else(|| invalid("missing required argument `node_id`"))?
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("`node_id` must be a non-empty string"))?
            .to_string();

        if let Some(apply) = obj.get("apply") {
            if obj.contains_key("depth") || obj.contains_key("apply_immediately") {
                return Err(invalid(
                    "`apply` cannot be combined with `depth` or `apply_immediately`",
                ));
            }
            let proposal_id = apply
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid("`apply` must be a proposal id"))?
                .to_string();
            return Ok(Request::Apply {
                node_id,
                proposal_id,
            });
        }

        let depth = match obj.get("depth") {
            None => Depth::Levels(1),
            Some(Value::String(s)) if s == "all" => Depth::All,
            Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
                Some(n) if n >= 1 => Depth::Levels(n),
                _ => {
                    return Err(invalid(
                        "`depth` must be an integer of 1 or more, or \"all\"",
                    ))
                }
            },
        };
        let apply_immediately = match obj.get("apply_immediately") {
            None => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| invalid("`apply_immediately` must be a boolean"))?,
        };
        Ok(Request::Start {
            node_id,
            depth,
            apply_immediately,
        })
    }
}

fn invalid(detail: impl Into<String>) -> ToolError {
    ToolError::new("invalid_args", detail)
}

fn tool_error(e: ProposalError) -> ToolError {
    let error = ToolError::new(e.code(), e.to_string());
    match e {
        ProposalError::Stale { path_or_id } => error.with("changed", path_or_id),
        _ => error,
    }
}

/// Failed tasks in the subtree of `node_id`, with the job that failed: the
/// ones whose new approach is a reframe.
fn failed_tasks(view: &View, node_id: &str) -> BTreeMap<String, String> {
    let tree = view.tree();
    std::iter::once(node_id.to_string())
        .chain(
            tree.descendants(node_id)
                .iter()
                .map(|f| f.node.node_id.clone()),
        )
        .filter(|id| tree.node(id).is_some_and(|f| f.node.grain == Grain::Task))
        .filter_map(|id| {
            let job = latest_job(view.links(), &id).filter(|j| j.state == JobState::Failed)?;
            Some((id, job.id.clone()))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

/// Everything the run future owns.
struct RunJob {
    engine: Arc<Engine>,
    sources: Arc<dyn LinkSources + Send + Sync>,
    stepper: Arc<dyn FrameStepper>,
    notifier: Arc<dyn FrameNotifier>,
    hooks: Arc<dyn RunHooks>,
    settings: LambertSettings,
    depth: Option<u32>,
    /// Failed task id to the id of its failed job, as the run started.
    failed_jobs: BTreeMap<String, String>,
    /// The `running` record saved at the start.
    record: RunRecord,
    /// `RunEnded` was appended (or tried) and the notice sent (or tried): each
    /// happens at most once, however the run ends.
    ended_logged: bool,
    notified: bool,
}

impl RunJob {
    async fn execute(mut self) {
        let mut record = self.record.clone();
        let session_id = record.session_id.clone().unwrap_or_default();
        let events = self.engine.events();

        let started = events.append(
            &session_id,
            EventType::RunStarted,
            json!({
                "run_id": record.run_id,
                "node_id": record.node_id,
                "depth": record.depth,
                "apply_immediately": record.apply_immediately,
            }),
            self.engine.clock().now(),
        );
        if let Err(e) = started {
            record.warnings.push(format!("event_log: {e}"));
        }

        let cx = RunContext {
            engine: self.engine.clone(),
            sources: self.sources.clone(),
            stepper: self.stepper.clone(),
            hooks: self.hooks.clone(),
            settings: self.settings.clone(),
            run_id: record.run_id.clone(),
            session_id: session_id.clone(),
            target: record.node_id.clone(),
            depth: self.depth,
            apply_immediately: record.apply_immediately,
            by: record.started_by.clone(),
        };
        let result = match AssertUnwindSafe(run_frame(cx)).catch_unwind().await {
            Ok(result) => result,
            Err(_) => RunResult {
                state: FrameRunState::Failed,
                failure: Some("internal: the framer run panicked".into()),
                draft: None,
                parts: ProposalParts::default(),
                cost_usd: 0.0,
                warnings: Vec::new(),
            },
        };

        self.conclude(&mut record, result);
        self.announce(&mut record);
    }

    /// Append `RunEnded` as the session's last event and send the notice,
    /// each at most once. A failure of either is noted on the record, never
    /// on the run's state.
    fn announce(&mut self, record: &mut RunRecord) {
        let saved_warnings = record.warnings.len();
        if !std::mem::replace(&mut self.ended_logged, true) {
            let ended = self.engine.events().append(
                record.session_id.as_deref().unwrap_or_default(),
                EventType::RunEnded,
                ended_payload(record),
                self.engine.clock().now(),
            );
            if let Err(e) = ended {
                record.warnings.push(format!("event_log: {e}"));
            }
        }
        if !std::mem::replace(&mut self.notified, true) {
            let notified = self.notifier.run_finished(
                record.tag.as_deref(),
                RunNotice {
                    run_id: record.run_id.clone(),
                    node_id: record.node_id.clone(),
                    state: record.state,
                    questions: record.questions.len(),
                },
            );
            if let Err(e) = notified {
                record.warnings.push(format!("notifier: {e}"));
            }
        }
        if record.warnings.len() != saved_warnings {
            // Best effort: the run's end state is already saved.
            let _ = self.engine.runs().save(record);
        }
    }

    /// Put the run's end on the record and save it: the proposal for a
    /// `proposed` or `needs_operator` run, the failure and cost otherwise.
    fn conclude(&self, record: &mut RunRecord, result: RunResult) {
        let runs = self.engine.runs();
        record.state = result.state;
        record.failure = result.failure;
        record.cost_usd = result.cost_usd;
        record.warnings.extend(result.warnings);
        record.finished_at = Some(self.engine.clock().now());
        if let Some(draft) = &result.draft {
            // The proposal's edits carry the hashes of this draft's start, so
            // the staleness check must compare against the same files.
            record.subtree_ids = started_with(draft);
            record.subtree_sha256 = draft
                .subtree_sha256()
                .iter()
                .filter(|(id, _)| record.subtree_ids.contains(id))
                .map(|(id, sha)| (id.clone(), sha.clone()))
                .collect();
        }

        let stored = match (result.state, result.draft.as_ref()) {
            // Nodes were written as the run went, so there is no proposal to
            // apply later; the operator answers and frames again.
            (FrameRunState::NeedsOperator, Some(_)) if record.apply_immediately => {
                record.questions = result
                    .parts
                    .questions
                    .iter()
                    .filter_map(|q| serde_json::to_value(q).ok())
                    .collect();
                runs.save(record)
            }
            (FrameRunState::Proposed | FrameRunState::NeedsOperator, Some(draft)) => {
                let mut proposal = proposal::build(draft, record, result.parts);
                proposal.history_reasons = self.reframe_reasons(draft);
                proposal::store(runs, record, &proposal, Some(result.state))
            }
            (FrameRunState::Proposed | FrameRunState::NeedsOperator, None) => Err(
                std::io::Error::other("the run ended without a draft to propose"),
            ),
            _ => runs.save(record),
        };
        if let Err(e) = stored {
            record.state = FrameRunState::Failed;
            record.failure = Some(format!("internal: could not save the run: {e}"));
            record.proposal = None;
            record.questions.clear();
            // Best effort: nothing more can be done if this fails too.
            let _ = runs.save(record);
        }

        if record.apply_immediately && record.state != FrameRunState::Failed {
            if let Some(draft) = &result.draft {
                self.note_reframes(record, draft);
            }
        }
    }

    /// Node id to the history reason of a failed task the run gave a new
    /// approach (or made a goal).
    fn reframe_reasons(&self, draft: &Draft) -> BTreeMap<String, String> {
        self.failed_jobs
            .iter()
            .filter(|(id, _)| reframed(draft, id))
            .map(|(id, job)| (id.clone(), format!("reframed after failed job {job}")))
            .collect()
    }

    /// `apply_immediately` wrote the nodes as it went, so the reasons go to
    /// history now.
    fn note_reframes(&self, record: &mut RunRecord, draft: &Draft) {
        let now = self.engine.clock().now();
        for (id, reason) in self.reframe_reasons(draft) {
            let mut entry = HistoryEntry::new(now, id, WRITER, "reframed by the framer");
            entry.reason = Some(reason);
            if let Err(e) = self.engine.history().append(&entry) {
                record.warnings.push(format!("history: {e}"));
            }
        }
    }
}

/// A run future that is dropped before it ended (the host never spawned it,
/// cancelled it, or a step after the loop panicked) must not leave its record
/// `running`: that would refuse every overlapping run until a restart.
impl Drop for RunJob {
    fn drop(&mut self) {
        if self.notified {
            return;
        }
        let runs = self.engine.runs();
        let mut record = runs
            .load(&self.record.run_id)
            .ok()
            .flatten()
            .unwrap_or_else(|| self.record.clone());
        if record.state == FrameRunState::Running {
            record.state = FrameRunState::Failed;
            record.failure = Some("internal: the run ended before it finished".into());
            record.finished_at = Some(self.engine.clock().now());
            let _ = runs.save(&record);
        }
        // A notifier that panics here would abort an unwinding thread.
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| self.announce(&mut record)));
    }
}

/// The subtree's ids as the draft started: its nodes less the ones it created.
fn started_with(draft: &Draft) -> Vec<String> {
    let created: BTreeSet<&str> = draft
        .ops()
        .iter()
        .filter(|op| matches!(op, DraftOp::Create { .. }))
        .map(DraftOp::node_id)
        .collect();
    draft
        .subtree()
        .iter()
        .filter(|id| !created.contains(id.as_str()))
        .cloned()
        .collect()
}

/// Whether the draft gave `node_id` a new approach or made it a goal.
fn reframed(draft: &Draft, node_id: &str) -> bool {
    draft.ops_for(node_id).iter().any(|op| match op {
        DraftOp::Edit { edits, .. } => edits.iter().any(|edit| match edit {
            KeyEdit::Set(key, _) | KeyEdit::Remove(key) => key == "approach" || key == "grain",
        }),
        DraftOp::Create { .. } => false,
    })
}

fn ended_payload(record: &RunRecord) -> Value {
    let mut payload = json!({
        "run_id": record.run_id,
        "state": record.state,
        "cost_usd": record.cost_usd,
    });
    if let Some(failure) = &record.failure {
        payload["failure"] = json!(failure);
    }
    payload
}
