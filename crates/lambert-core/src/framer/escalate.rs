//! Question escalation: what the framer does when a node hits a fork it
//! cannot settle from its PRD and its ancestors' approaches.
//!
//! [`settle_fork`] is the one call the loop makes on `Assessment::Fork`.
//! Under an effective `pick_and_record` mode the forking node picks and
//! records why. Otherwise the question is passed to the parent framer, then
//! each further ancestor up to the root of the real tree (inside this run's
//! subtree or not). Only a question no ancestor answers is surfaced: the node
//! is blocked on it and the operator is asked.

use std::sync::atomic::{AtomicU32, Ordering};

use chrono::{DateTime, Utc};
use serde_json::json;

use super::draft::{Draft, DraftError, SharedDraft};
use super::{
    Answer, AnswerInput, FrameStepper, NodeView, OptionDraft, Pick as PickStep, PickInput,
    StepError,
};
use crate::clock::rfc3339_central;
use crate::editor::YamlOut;
use crate::events::schema::{EventRef, EventType};
use crate::events::store::EventStore;
use crate::schema::{Approach, FramerMode, Interfaces, Pick, Question, QuestionOption, Stamp};
use crate::write::KeyEdit;

/// A fork a stepper reported: what is undecided and the options it saw.
#[derive(Debug, Clone, PartialEq)]
pub struct Fork {
    pub what: String,
    pub context: String,
    pub options: Vec<OptionDraft>,
}

/// What settling a fork needs from the run.
pub struct EscalationCx<'a> {
    pub stepper: &'a dyn FrameStepper,
    pub draft: &'a SharedDraft,
    pub events: &'a EventStore,
    pub session_id: &'a str,
    /// The requirements epoch of the tree's root, for the loop's own records.
    pub epoch: u32,
    pub now: DateTime<Utc>,
    /// Shared by every fork of one run, so question ids (`q1`, `q2`, ...) are
    /// unique within it.
    pub next_question_id: &'a AtomicU32,
}

/// How a fork was settled. `cost_usd` sums every step the settlement called.
#[derive(Debug, Clone, PartialEq)]
pub enum ForkOutcome {
    /// `pick_and_record`: the node chose and recorded why. Nothing is blocked.
    Picked {
        chose: String,
        reason: String,
        history_line: String,
        cost_usd: f64,
    },
    /// An ancestor answered; the loop resumes the node with the answer.
    Answered {
        by: String,
        label: String,
        reason: String,
        answered_at: EventRef,
        cost_usd: f64,
    },
    /// No ancestor answered; the node is blocked on the question.
    Surfaced { question: Question, cost_usd: f64 },
}

pub async fn settle_fork(
    cx: &EscalationCx<'_>,
    node_id: &str,
    fork: Fork,
) -> Result<ForkOutcome, StepError> {
    check_fork(&fork)?;
    let question = question_for(cx, node_id, &fork);
    let mode = lock_draft(cx, |d| d.tree().effective_framer_mode(node_id));
    match mode {
        FramerMode::PickAndRecord => pick_and_record(cx, node_id, &fork, question).await,
        FramerMode::StopAndAsk => ask_up_the_chain(cx, node_id, question).await,
    }
}

async fn pick_and_record(
    cx: &EscalationCx<'_>,
    node_id: &str,
    fork: &Fork,
    question: Question,
) -> Result<ForkOutcome, StepError> {
    let (node, ancestors) = views_of(cx, node_id)?;
    let step = cx
        .stepper
        .pick(PickInput {
            node,
            ancestors,
            question,
        })
        .await?;
    let PickStep {
        chose,
        rejected,
        reason,
    } = step.value;
    for label in std::iter::once(&chose).chain(&rejected) {
        check_label(&fork.options, label)?;
    }

    let pick = Pick {
        question: fork.what.clone(),
        chose: chose.clone(),
        rejected: rejected.clone(),
        reason: reason.clone(),
        at: stamp(cx.now),
    };
    lock_draft(cx, |d| record_pick(d, node_id, pick))?;
    append(
        cx,
        EventType::AutoDecided,
        json!({
            "node_id": node_id,
            "question": { "what": fork.what, "options": fork.options },
            "chose": chose,
            "rejected": rejected,
            "reason": reason,
        }),
    )?;
    let history_line = format!("auto-decided: chose {chose} over {}", rejected.join(", "));
    Ok(ForkOutcome::Picked {
        chose,
        reason,
        history_line,
        cost_usd: step.cost_usd,
    })
}

async fn ask_up_the_chain(
    cx: &EscalationCx<'_>,
    node_id: &str,
    question: Question,
) -> Result<ForkOutcome, StepError> {
    let raised = append(
        cx,
        EventType::QuestionRaised,
        json!({
            "question_id": question.question_id,
            "node_id": node_id,
            "what": question.what,
            "context": question.context,
            "options": question.options,
        }),
    )?;

    let askable: Vec<String> = lock_draft(cx, |d| {
        d.ancestors(node_id)
            .into_iter()
            .map(|n| n.node_id.clone())
            .collect()
    });
    let mut cost_usd = 0.0;
    for at in askable {
        let (view, ancestors) = views_of(cx, &at)?;
        let step = cx
            .stepper
            .answer(AnswerInput {
                at: view,
                ancestors,
                question: question.clone(),
            })
            .await?;
        cost_usd += step.cost_usd;
        if let Answer::Chose { label, reason } = step.value {
            let options: Vec<OptionDraft> = question
                .options
                .iter()
                .map(|o| OptionDraft {
                    label: o.label.clone(),
                    summary: o.summary.clone(),
                })
                .collect();
            check_label(&options, &label)?;
            let answered_at = append(
                cx,
                EventType::QuestionAnswered,
                json!({
                    "question_id": question.question_id,
                    "resolved_at": raised,
                    "answer": { "by": at, "label": label, "reason": reason },
                }),
            )?;
            return Ok(ForkOutcome::Answered {
                by: at,
                label,
                reason,
                answered_at,
                cost_usd,
            });
        }
    }

    lock_draft(cx, |d| block_on(d, node_id, &question))?;
    Ok(ForkOutcome::Surfaced { question, cost_usd })
}

// ---------------------------------------------------------------------------
// Building and checking
// ---------------------------------------------------------------------------

/// The same question is the stepper's input and, if nobody answers, the
/// blocked node's `blocked_reason`, which must validate; so reject here what
/// would not.
fn check_fork(fork: &Fork) -> Result<(), StepError> {
    let bad = |detail: &str| Err(StepError::BadOutput(format!("fork: {detail}")));
    if fork.what.trim().is_empty() {
        return bad("what is empty");
    }
    if fork.options.len() < 2 {
        return bad("needs at least two options");
    }
    if fork
        .options
        .iter()
        .any(|o| o.label.trim().is_empty() || o.summary.trim().is_empty())
    {
        return bad("every option needs a label and a summary");
    }
    Ok(())
}

fn check_label(options: &[OptionDraft], label: &str) -> Result<(), StepError> {
    if options.iter().any(|o| o.label == label) {
        Ok(())
    } else {
        Err(StepError::BadOutput(format!(
            "\"{label}\" is not one of the question's options"
        )))
    }
}

fn question_for(cx: &EscalationCx<'_>, node_id: &str, fork: &Fork) -> Question {
    let n = cx.next_question_id.fetch_add(1, Ordering::SeqCst) + 1;
    Question {
        question_id: format!("q{n}"),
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
        escalated_at: Some(stamp(cx.now)),
    }
}

fn stamp(now: DateTime<Utc>) -> Stamp {
    Stamp::At(
        DateTime::parse_from_rfc3339(&rfc3339_central(now)).expect("rfc3339_central is RFC 3339"),
    )
}

fn lock_draft<R>(cx: &EscalationCx<'_>, f: impl FnOnce(&mut Draft) -> R) -> R {
    f(&mut cx.draft.lock().unwrap_or_else(|e| e.into_inner()))
}

fn append(
    cx: &EscalationCx<'_>,
    kind: EventType,
    payload: serde_json::Value,
) -> Result<EventRef, StepError> {
    cx.events
        .append(cx.session_id, kind, payload, cx.now)
        .map_err(|e| StepError::CliFailed(format!("event log: {e}")))
}

/// A node as a step sees it, and its own ancestors (nearest first).
fn views_of(cx: &EscalationCx<'_>, id: &str) -> Result<(NodeView, Vec<NodeView>), StepError> {
    lock_draft(cx, |d| {
        let view = |n: &crate::schema::Node| NodeView {
            id: n.node_id.clone(),
            title: n.title.clone(),
            grain: n.grain,
            status: n.status,
            body: d.body(&n.node_id).unwrap_or_default().to_string(),
            approach: n.approach.clone(),
        };
        let node = d
            .node(id)
            .ok_or_else(|| StepError::BadOutput(format!("unknown node {id}")))?;
        Ok((view(node), d.ancestors(id).into_iter().map(view).collect()))
    })
}

// ---------------------------------------------------------------------------
// Draft edits
// ---------------------------------------------------------------------------

/// Append `pick` to the node's `approach.pick_reason`. A node with no approach
/// yet gets a block holding the pick; the validator requires a summary and a
/// commit time, so those are a placeholder the node's real approach replaces
/// (its `pick_reason` is kept).
fn record_pick(draft: &mut Draft, node_id: &str, pick: Pick) -> Result<(), StepError> {
    let mut approach = draft
        .node(node_id)
        .ok_or_else(|| StepError::BadOutput(format!("unknown node {node_id}")))?
        .approach
        .clone()
        .unwrap_or_else(|| Approach {
            summary: "No approach committed yet; the framer picked at a fork.".into(),
            commits_to: Vec::new(),
            touches: Vec::new(),
            interfaces: Interfaces {
                changes: Vec::new(),
                uses: Vec::new(),
            },
            constraints_read: Vec::new(),
            committed_at: pick.at,
            pick_reason: Vec::new(),
            estimated_lines: 0,
        });
    approach.pick_reason.push(pick);
    draft
        .edit(
            node_id,
            vec![KeyEdit::Set("approach".into(), approach_out(&approach))],
        )
        .map_err(draft_failed)
}

/// Block the node on the question: `blocked_on`, and the question itself as
/// `blocked_reason`.
fn block_on(draft: &mut Draft, node_id: &str, q: &Question) -> Result<(), StepError> {
    draft
        .edit(
            node_id,
            vec![
                KeyEdit::Set("status".into(), YamlOut::str("blocked")),
                KeyEdit::Set(
                    "blocked_on".into(),
                    YamlOut::strs([format!("question:{}", q.question_id)]),
                ),
                KeyEdit::Set("blocked_reason".into(), question_out(q)),
            ],
        )
        .map_err(draft_failed)
}

fn draft_failed(e: DraftError) -> StepError {
    StepError::CliFailed(format!("draft: {e}"))
}

pub(super) fn approach_out(a: &Approach) -> YamlOut {
    let mut block = vec![
        ("summary".to_string(), YamlOut::str(&a.summary)),
        (
            "commits_to".to_string(),
            YamlOut::strs(a.commits_to.clone()),
        ),
        ("touches".to_string(), YamlOut::strs(a.touches.clone())),
        (
            "interfaces".to_string(),
            YamlOut::Map(vec![
                (
                    "changes".to_string(),
                    YamlOut::strs(a.interfaces.changes.clone()),
                ),
                ("uses".to_string(), YamlOut::strs(a.interfaces.uses.clone())),
            ]),
        ),
        (
            "constraints_read".to_string(),
            YamlOut::strs(a.constraints_read.clone()),
        ),
        ("committed_at".to_string(), stamp_out(&a.committed_at)),
    ];
    if !a.pick_reason.is_empty() {
        let picks = a
            .pick_reason
            .iter()
            .map(|p| {
                YamlOut::Map(vec![
                    ("question".to_string(), YamlOut::str(&p.question)),
                    ("chose".to_string(), YamlOut::str(&p.chose)),
                    ("rejected".to_string(), YamlOut::strs(p.rejected.clone())),
                    ("reason".to_string(), YamlOut::str(&p.reason)),
                    ("at".to_string(), stamp_out(&p.at)),
                ])
            })
            .collect();
        block.push(("pick_reason".to_string(), YamlOut::List(picks)));
    }
    YamlOut::Map(block)
}

fn question_out(q: &Question) -> YamlOut {
    let mut map = vec![
        ("question_id".to_string(), YamlOut::str(&q.question_id)),
        ("what".to_string(), YamlOut::str(&q.what)),
    ];
    // The validator rejects an empty `context`; absent means empty.
    if !q.context.trim().is_empty() {
        map.push(("context".to_string(), YamlOut::str(&q.context)));
    }
    map.push((
        "options".to_string(),
        YamlOut::List(
            q.options
                .iter()
                .map(|o| {
                    YamlOut::Map(vec![
                        ("label".to_string(), YamlOut::str(&o.label)),
                        ("summary".to_string(), YamlOut::str(&o.summary)),
                    ])
                })
                .collect(),
        ),
    ));
    if let Some(from) = &q.escalated_from {
        map.push(("escalated_from".to_string(), YamlOut::str(from)));
    }
    if let Some(at) = &q.escalated_at {
        map.push(("escalated_at".to_string(), stamp_out(at)));
    }
    YamlOut::Map(map)
}

fn stamp_out(stamp: &Stamp) -> YamlOut {
    match stamp {
        Stamp::Date(d) => YamlOut::Date(*d),
        Stamp::At(at) => YamlOut::Str(at.to_rfc3339()),
    }
}
