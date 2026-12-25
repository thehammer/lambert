//! The real summarizer: one headless Claude Code run turns a lineage's events
//! into prose.
//!
//! [`ClaudeSummarizer`] builds a [`RunSpec`] and hands it to the host's
//! [`HeadlessRunner`]; it starts no process itself. The run has no tools at all
//! and no MCP server, the budget is the caller's, and the answer is plain text
//! (no JSON schema). The system prompt is `prompts/summarize.md` alone. There
//! is no retry: the caller degrades gracefully when a summary is missing.
//!
//! An error never carries the model's text: only a short class.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use super::runner::{HeadlessRunner, RunSpec, RunnerError};
use crate::config::LambertSettings;
use crate::events::schema::Event;
use crate::events::summarize::{SummarizeError, Summarized, Summarizer};

const SYSTEM_PROMPT: &str = include_str!("prompts/summarize.md");

/// The CLI's `subtype` for a run that spent its `--max-budget-usd`.
const BUDGET_SUBTYPE: &str = "error_max_budget_usd";

/// The fields of a `--output-format json` result this summarizer reads.
#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    subtype: Option<String>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    total_cost_usd: Option<f64>,
}

/// A [`Summarizer`] backed by one headless Claude Code run per summary.
pub struct ClaudeSummarizer {
    runner: Arc<dyn HeadlessRunner>,
    model: String,
    root: PathBuf,
    timeout: Duration,
}

impl ClaudeSummarizer {
    /// How long one summary may run unless [`Self::with_timeout`] says
    /// otherwise.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

    /// A summarizer that runs in `root` with the model from `settings`.
    pub fn new(runner: Arc<dyn HeadlessRunner>, settings: &LambertSettings, root: PathBuf) -> Self {
        Self {
            runner,
            model: settings.framer_model.clone(),
            root,
            timeout: Self::DEFAULT_TIMEOUT,
        }
    }

    /// Set the timeout of each summary.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn spec(&self, events: &[Event], budget_usd: f64) -> Result<RunSpec, SummarizeError> {
        let mut stdin = String::from("Summarize the events below.\n\n");
        for event in events {
            let line = serde_json::to_string(event)
                .map_err(|_| SummarizeError::Failed("the events do not serialise".into()))?;
            stdin.push_str(&line);
            stdin.push('\n');
        }
        let args = [
            "-p",
            "--output-format",
            "json",
            "--model",
            &self.model,
            "--max-budget-usd",
            &budget_usd.to_string(),
            "--tools",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--no-session-persistence",
            "--setting-sources",
            "project",
            "--system-prompt",
            SYSTEM_PROMPT,
        ];
        Ok(RunSpec {
            args: args.iter().map(|a| a.to_string()).collect(),
            stdin,
            cwd: self.root.clone(),
            env: vec![("LAMBERT_FRAMER".into(), "1".into())],
            timeout: self.timeout,
        })
    }
}

#[async_trait]
impl Summarizer for ClaudeSummarizer {
    async fn summarize(
        &self,
        events: &[Event],
        budget_usd: f64,
    ) -> Result<Summarized, SummarizeError> {
        let spec = self.spec(events, budget_usd)?;
        let out = match self.runner.run(spec).await {
            Ok(out) => out,
            Err(RunnerError::Timeout) => return Err(failed("timeout")),
            Err(RunnerError::Spawn(_)) => return Err(failed("spawn")),
        };
        let envelope = serde_json::from_str::<Envelope>(&out.stdout).ok();
        if envelope.as_ref().and_then(|e| e.subtype.as_deref()) == Some(BUDGET_SUBTYPE) {
            return Err(SummarizeError::BudgetExhausted);
        }
        match out.exit_code {
            Some(0) => {}
            Some(code) => return Err(failed(&format!("exit {code}"))),
            None => return Err(failed("killed")),
        }
        let Some(envelope) = envelope else {
            return Err(failed("bad_output"));
        };
        if envelope.is_error {
            return Err(failed("is_error"));
        }
        let content = envelope.result.unwrap_or_default().trim().to_string();
        if content.is_empty() {
            return Err(failed("empty_result"));
        }
        Ok(Summarized {
            content,
            cost_usd: envelope.total_cost_usd.unwrap_or(0.0),
        })
    }
}

fn failed(class: &str) -> SummarizeError {
    SummarizeError::Failed(class.to_string())
}
