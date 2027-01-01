//! The real stepper: each step is one headless Claude Code run.
//!
//! [`ClaudeStepper`] builds a [`RunSpec`] per step and hands it to the host's
//! [`HeadlessRunner`]; it starts no process itself. Every run is read-only and
//! capped: the file tools are `Read`, `Grep` and `Glob` only, no MCP server is
//! loaded, and the step budget comes from [`LambertSettings`]. The step's
//! system prompt is `prompts/system.md` followed by the step's own prompt; the
//! step input goes to stdin as pretty JSON under a one-line instruction; the
//! answer is held to the step's JSON Schema from [`super::schema`].
//!
//! A failed attempt is retried once and the cost of both attempts is summed.
//! An error carries a short class, an exit code, the CLI's own `subtype` or a
//! JSON path. One addition: when the CLI exits non-zero with an error
//! envelope, its `result` is added as one line of at most 200 characters, so
//! the reason (an API error, say) is visible. On exit 0 no text from the
//! envelope's `result` or the answer is ever carried.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::runner::{HeadlessRunner, RunOutput, RunSpec, RunnerError};
use super::schema::{answer_schema, frame_node_schema, pick_schema, resolve_schema};
use super::{
    Answer, AnswerInput, Assessment, FrameInput, FrameStepper, Pick, PickInput, ResolutionDraft,
    ResolveInput, Step, StepError,
};
use crate::config::LambertSettings;

const SYSTEM_PROMPT: &str = include_str!("prompts/system.md");

/// The read-only file tools a step may use; nothing else is available.
const TOOLS: &str = "Read,Grep,Glob";

/// What differs between the four step kinds.
struct StepKind {
    schema: fn() -> Value,
    prompt: &'static str,
    /// The first line of stdin, above the input JSON.
    header: &'static str,
}

const FRAME_NODE: StepKind = StepKind {
    schema: frame_node_schema,
    prompt: include_str!("prompts/frame_node.md"),
    header: "Frame the node in this input (step: frame_node).",
};

const RESOLVE: StepKind = StepKind {
    schema: resolve_schema,
    prompt: include_str!("prompts/resolve.md"),
    header: "Resolve the unresolved conflicts in this input (step: resolve).",
};

const ANSWER: StepKind = StepKind {
    schema: answer_schema,
    prompt: include_str!("prompts/answer.md"),
    header: "Answer or escalate the question in this input (step: answer).",
};

const PICK: StepKind = StepKind {
    schema: pick_schema,
    prompt: include_str!("prompts/pick.md"),
    header: "Pick between the options of the question in this input (step: pick).",
};

/// Wrapper structs that mirror the top-level property the schema adds around
/// variants that use `oneOf` (the API rejects `oneOf` at the schema root).
#[derive(Deserialize)]
struct AssessmentWrapper {
    assessment: Assessment,
}

#[derive(Deserialize)]
struct AnswerWrapper {
    answer: Answer,
}

/// The `resolve` answer as the schema wraps it.
#[derive(Deserialize)]
struct Resolutions {
    resolutions: Vec<ResolutionDraft>,
}

/// The fields of a `--output-format json` result this stepper reads.
#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    subtype: Option<String>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    structured_output: Option<Value>,
    #[serde(default)]
    total_cost_usd: Option<f64>,
}

/// A [`FrameStepper`] backed by headless Claude Code runs.
pub struct ClaudeStepper {
    runner: Arc<dyn HeadlessRunner>,
    model: String,
    step_budget_usd: f64,
    root: PathBuf,
    timeout: Duration,
}

impl ClaudeStepper {
    /// How long one step may run unless [`Self::with_timeout`] says otherwise.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15 * 60);

    /// A stepper whose runs read the checkout at `root`, the tree being
    /// planned against, with the model and step budget from `settings`.
    pub fn new(runner: Arc<dyn HeadlessRunner>, settings: &LambertSettings, root: PathBuf) -> Self {
        Self {
            runner,
            model: settings.framer_model.clone(),
            step_budget_usd: settings.framer_step_budget_usd,
            root,
            timeout: Self::DEFAULT_TIMEOUT,
        }
    }

    /// Set the timeout of each step.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Run one step, retrying a failed attempt once. The cost is summed over
    /// both attempts.
    async fn step<T: DeserializeOwned>(
        &self,
        kind: &StepKind,
        input: &impl Serialize,
    ) -> Result<Step<T>, StepError> {
        let spec = self.spec(kind, input)?;
        let (first_cost, first) = parse(self.runner.run(spec.clone()).await);
        if let Ok(value) = first {
            return Ok(Step {
                value,
                cost_usd: first_cost,
            });
        }
        let (retry_cost, retry) = parse(self.runner.run(spec).await);
        retry.map(|value| Step {
            value,
            cost_usd: first_cost + retry_cost,
        })
    }

    fn spec(&self, kind: &StepKind, input: &impl Serialize) -> Result<RunSpec, StepError> {
        let input = serde_json::to_string_pretty(input)
            .map_err(|_| StepError::BadOutput("the step input does not serialise".into()))?;
        let args = [
            "-p",
            "--output-format",
            "json",
            "--json-schema",
            &(kind.schema)().to_string(),
            "--model",
            &self.model,
            "--max-budget-usd",
            &self.step_budget_usd.to_string(),
            "--tools",
            TOOLS,
            "--allowedTools",
            TOOLS,
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--no-session-persistence",
            "--setting-sources",
            "project",
            "--system-prompt",
            &format!("{SYSTEM_PROMPT}\n\n{}", kind.prompt),
        ];
        Ok(RunSpec {
            args: args.iter().map(|a| a.to_string()).collect(),
            stdin: format!("{}\n\n{input}\n", kind.header),
            cwd: self.root.clone(),
            env: vec![("LAMBERT_FRAMER".into(), "1".into())],
            timeout: self.timeout,
        })
    }
}

#[async_trait]
impl FrameStepper for ClaudeStepper {
    async fn frame_node(&self, input: FrameInput) -> Result<Step<Assessment>, StepError> {
        let step: Step<AssessmentWrapper> = self.step(&FRAME_NODE, &input).await?;
        Ok(Step {
            value: step.value.assessment,
            cost_usd: step.cost_usd,
        })
    }

    async fn resolve(&self, input: ResolveInput) -> Result<Step<Vec<ResolutionDraft>>, StepError> {
        let step: Step<Resolutions> = self.step(&RESOLVE, &input).await?;
        Ok(Step {
            value: step.value.resolutions,
            cost_usd: step.cost_usd,
        })
    }

    async fn answer(&self, input: AnswerInput) -> Result<Step<Answer>, StepError> {
        let step: Step<AnswerWrapper> = self.step(&ANSWER, &input).await?;
        Ok(Step {
            value: step.value.answer,
            cost_usd: step.cost_usd,
        })
    }

    async fn pick(&self, input: PickInput) -> Result<Step<Pick>, StepError> {
        self.step(&PICK, &input).await
    }
}

/// One attempt's cost (zero when unknown) and its decoded answer or error.
fn parse<T: DeserializeOwned>(run: Result<RunOutput, RunnerError>) -> (f64, Result<T, StepError>) {
    let out = match run {
        Ok(out) => out,
        Err(RunnerError::Timeout) => return (0.0, Err(StepError::Timeout)),
        Err(RunnerError::Spawn(_)) => return (0.0, Err(StepError::CliFailed("spawn".into()))),
    };
    let envelope = serde_json::from_str::<Envelope>(&out.stdout);
    let cost = envelope
        .as_ref()
        .ok()
        .and_then(|e| e.total_cost_usd)
        .unwrap_or(0.0);
    let subtype = envelope.as_ref().ok().and_then(subtype_class);
    // The CLI's own reason (an API error, say), only when it exits non-zero:
    // on exit 0, `result` may be the model's text.
    let error_detail = envelope
        .as_ref()
        .ok()
        .filter(|_| matches!(out.exit_code, Some(code) if code != 0))
        .and_then(error_line);
    let failed = |class: String| {
        let class = match &subtype {
            Some(s) => format!("{class} ({s})"),
            None => class,
        };
        let class = match &error_detail {
            Some(detail) => format!("{class}: {detail}"),
            None => class,
        };
        (cost, Err(StepError::CliFailed(class)))
    };
    match out.exit_code {
        Some(0) => {}
        Some(code) => return failed(format!("exit {code}")),
        None => return failed("killed".into()),
    }
    let envelope = match envelope {
        Ok(e) => e,
        Err(e) => return (cost, Err(bad_json("the CLI output", &e))),
    };
    if envelope.is_error {
        return failed("is_error".into());
    }
    (cost, decode(envelope))
}

/// The answer: `structured_output` when present, else `result` read as JSON.
fn decode<T: DeserializeOwned>(envelope: Envelope) -> Result<T, StepError> {
    let answer = match (envelope.structured_output, envelope.result) {
        (Some(v), _) if !v.is_null() => v,
        (_, Some(Value::String(text))) => {
            serde_json::from_str(&text).map_err(|e| bad_json("result", &e))?
        }
        (_, Some(v)) if !v.is_null() => v,
        _ => return Err(StepError::BadOutput("no answer in the CLI output".into())),
    };
    serde_path_to_error::deserialize(answer)
        .map_err(|e| StepError::BadOutput(format!("the answer does not decode at {}", e.path())))
}

/// Where JSON text failed to parse; never the text itself.
fn bad_json(what: &str, e: &serde_json::Error) -> StepError {
    StepError::BadOutput(format!(
        "{what} is not valid JSON (line {}, column {})",
        e.line(),
        e.column()
    ))
}

/// The longest CLI error detail an error carries, in characters.
const ERROR_DETAIL_MAX_CHARS: usize = 200;

/// The `result` text of an error envelope, as one short line.
fn error_line(envelope: &Envelope) -> Option<String> {
    let Some(Value::String(text)) = &envelope.result else {
        return None;
    };
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (envelope.is_error && !line.is_empty())
        .then(|| line.chars().take(ERROR_DETAIL_MAX_CHARS).collect())
}

/// The CLI's `subtype`, when it looks like a class name (`error_max_turns`)
/// rather than free text.
fn subtype_class(envelope: &Envelope) -> Option<String> {
    envelope
        .subtype
        .as_ref()
        .filter(|s| {
            !s.is_empty() && s.len() <= 40 && s.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        })
        .cloned()
}
