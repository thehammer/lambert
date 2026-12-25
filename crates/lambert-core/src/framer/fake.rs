//! Test doubles for the framer: a scripted [`FrameStepper`] and a recording
//! [`FrameNotifier`].
//!
//! Compiled under `cfg(test)` and the `test-support` feature, so this crate's
//! tests, later framer slices and a host's own tests drive the framer with the
//! same fake. The crate has no timer and no runtime: a delay is honoured
//! through a sleeper the test injects (`tokio::time::sleep` in a tokio test).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde::Serialize;
use serde_json::Value;

use super::{
    Answer, AnswerInput, Assessment, FrameInput, FrameNotifier, FrameStepper, Pick, PickInput,
    ResolutionDraft, ResolveInput, RunNotice, Step, StepError,
};

/// Which of the four judgments a call was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepKind {
    FrameNode,
    Resolve,
    Answer,
    Pick,
}

/// Waits for a duration without a runtime of the crate's own.
pub type Sleeper = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>;

type Queue<T> = VecDeque<Result<Step<T>, StepError>>;

#[derive(Default)]
struct Script {
    frame_node: HashMap<String, Queue<Assessment>>,
    resolve: HashMap<String, Queue<Vec<ResolutionDraft>>>,
    answer: HashMap<String, Queue<Answer>>,
    pick: HashMap<String, Queue<Pick>>,
}

/// A [`FrameStepper`] that plays back scripted responses.
///
/// Responses are keyed by node and kind and played first in, first out. The
/// node is the one the step is *about*: `node.id` for `frame_node` and `pick`,
/// `parent.id` for `resolve`, and `at.id` (the ancestor being asked) for
/// `answer`. An unscripted call, or an exhausted queue, answers
/// `StepError::BadOutput("unscripted step")`.
#[derive(Default)]
pub struct ScriptedStepper {
    script: Mutex<Script>,
    calls: Mutex<Vec<(StepKind, String, Value)>>,
    delay: Option<(Duration, Sleeper)>,
}

impl ScriptedStepper {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wait `delay` through `sleeper` before every step answers.
    pub fn with_delay(mut self, delay: Duration, sleeper: Sleeper) -> Self {
        self.delay = Some((delay, sleeper));
        self
    }

    pub fn on_frame_node(
        self,
        node_id: &str,
        response: Result<Step<Assessment>, StepError>,
    ) -> Self {
        self.script_mut(|s| {
            s.frame_node
                .entry(node_id.into())
                .or_default()
                .push_back(response)
        });
        self
    }

    pub fn on_resolve(
        self,
        parent_id: &str,
        response: Result<Step<Vec<ResolutionDraft>>, StepError>,
    ) -> Self {
        self.script_mut(|s| {
            s.resolve
                .entry(parent_id.into())
                .or_default()
                .push_back(response)
        });
        self
    }

    /// Script what the ancestor `at_id` answers when asked.
    pub fn on_answer(self, at_id: &str, response: Result<Step<Answer>, StepError>) -> Self {
        self.script_mut(|s| {
            s.answer
                .entry(at_id.into())
                .or_default()
                .push_back(response)
        });
        self
    }

    pub fn on_pick(self, node_id: &str, response: Result<Step<Pick>, StepError>) -> Self {
        self.script_mut(|s| {
            s.pick
                .entry(node_id.into())
                .or_default()
                .push_back(response)
        });
        self
    }

    /// Every call so far, in order: its kind, the node it was about and its
    /// input as JSON.
    pub fn calls(&self) -> Vec<(StepKind, String, Value)> {
        lock(&self.calls).clone()
    }

    fn script_mut(&self, f: impl FnOnce(&mut Script)) {
        f(&mut lock(&self.script));
    }

    async fn step<I: Serialize, T>(
        &self,
        kind: StepKind,
        node_id: &str,
        input: &I,
        pop: impl FnOnce(&mut Script) -> Option<Result<Step<T>, StepError>>,
    ) -> Result<Step<T>, StepError> {
        lock(&self.calls).push((
            kind,
            node_id.to_string(),
            serde_json::to_value(input).unwrap_or(Value::Null),
        ));
        if let Some((delay, sleeper)) = &self.delay {
            sleeper(*delay).await;
        }
        let next = pop(&mut lock(&self.script));
        next.unwrap_or_else(|| Err(StepError::BadOutput("unscripted step".into())))
    }
}

#[async_trait]
impl FrameStepper for ScriptedStepper {
    async fn frame_node(&self, input: FrameInput) -> Result<Step<Assessment>, StepError> {
        let id = input.node.id.clone();
        self.step(StepKind::FrameNode, &id, &input, |s| {
            s.frame_node.get_mut(&id).and_then(VecDeque::pop_front)
        })
        .await
    }

    async fn resolve(&self, input: ResolveInput) -> Result<Step<Vec<ResolutionDraft>>, StepError> {
        let id = input.parent.id.clone();
        self.step(StepKind::Resolve, &id, &input, |s| {
            s.resolve.get_mut(&id).and_then(VecDeque::pop_front)
        })
        .await
    }

    async fn answer(&self, input: AnswerInput) -> Result<Step<Answer>, StepError> {
        let id = input.at.id.clone();
        self.step(StepKind::Answer, &id, &input, |s| {
            s.answer.get_mut(&id).and_then(VecDeque::pop_front)
        })
        .await
    }

    async fn pick(&self, input: PickInput) -> Result<Step<Pick>, StepError> {
        let id = input.node.id.clone();
        self.step(StepKind::Pick, &id, &input, |s| {
            s.pick.get_mut(&id).and_then(VecDeque::pop_front)
        })
        .await
    }
}

/// A [`FrameNotifier`] that remembers every notice it was given.
#[derive(Default)]
pub struct RecordingNotifier {
    notices: Mutex<Vec<(Option<String>, RunNotice)>>,
    fail: bool,
}

impl RecordingNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    /// A notifier that records the notice, then returns `Err`.
    pub fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }

    pub fn notices(&self) -> Vec<(Option<String>, RunNotice)> {
        lock(&self.notices).clone()
    }
}

impl FrameNotifier for RecordingNotifier {
    fn run_finished(&self, tag: Option<&str>, notice: RunNotice) -> Result<(), String> {
        lock(&self.notices).push((tag.map(str::to_string), notice));
        if self.fail {
            Err("notifier failed".into())
        } else {
            Ok(())
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
