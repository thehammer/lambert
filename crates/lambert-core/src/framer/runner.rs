//! The headless-run port: how a stepper reaches a model without this crate
//! starting a process.
//!
//! A stepper builds a [`RunSpec`] (argv, stdin, working directory,
//! environment, timeout) and hands it to a [`HeadlessRunner`] the host
//! implements. [`FakeRunner`] is the test double, compiled under `test` or the
//! `test-support` feature.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;

/// Runs one headless CLI invocation and returns what it printed.
///
/// What the host must guarantee:
///
/// - **Kill on drop and on timeout.** When the returned future is dropped, or
///   [`RunSpec::timeout`] elapses (then the answer is
///   [`RunnerError::Timeout`]), the child process is killed, not left running.
/// - **stderr is never logged verbatim.** It may carry prompt or file content;
///   the runner discards it.
/// - **No inherited MCP config.** The child sees no MCP servers beyond what
///   [`RunSpec::args`] and [`RunSpec::env`] give it.
///
/// Object-safe: hold it as `Arc<dyn HeadlessRunner>`.
#[async_trait]
pub trait HeadlessRunner: Send + Sync {
    async fn run(&self, spec: RunSpec) -> Result<RunOutput, RunnerError>;
}

/// One invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSpec {
    /// Arguments after the executable; the runner prepends the executable it
    /// resolved.
    pub args: Vec<String>,
    /// Written to the child's stdin.
    pub stdin: String,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
}

/// What a finished invocation printed.
#[derive(Debug, Clone, PartialEq)]
pub struct RunOutput {
    /// `None` when the process ended without an exit code (killed by a signal).
    pub exit_code: Option<i32>,
    pub stdout: String,
}

/// Why no output came back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    Timeout,
    /// The process could not be started. Carries a short class only, never
    /// the command line or the OS message verbatim.
    Spawn(String),
}

#[cfg(any(test, feature = "test-support"))]
pub use fake::{claude_json, FakeRunner};

#[cfg(any(test, feature = "test-support"))]
mod fake {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::{json, Value};

    use super::{HeadlessRunner, RunOutput, RunSpec, RunnerError};

    /// Records every [`RunSpec`] and answers from a FIFO of canned results.
    /// An empty queue answers `Spawn("no canned result")`.
    #[derive(Debug, Default)]
    pub struct FakeRunner {
        state: Mutex<State>,
    }

    #[derive(Debug, Default)]
    struct State {
        specs: Vec<RunSpec>,
        queue: VecDeque<Result<RunOutput, RunnerError>>,
    }

    impl FakeRunner {
        pub fn new() -> Self {
            Self::default()
        }

        /// Queue a finished run.
        pub fn push_stdout(&self, exit_code: Option<i32>, stdout: &str) {
            self.push(Ok(RunOutput {
                exit_code,
                stdout: stdout.to_string(),
            }));
        }

        /// Queue a failure.
        pub fn push_error(&self, error: RunnerError) {
            self.push(Err(error));
        }

        /// Every spec received so far, in order.
        pub fn specs(&self) -> Vec<RunSpec> {
            self.lock().specs.clone()
        }

        fn push(&self, result: Result<RunOutput, RunnerError>) {
            self.lock().queue.push_back(result);
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, State> {
            self.state.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    #[async_trait]
    impl HeadlessRunner for FakeRunner {
        async fn run(&self, spec: RunSpec) -> Result<RunOutput, RunnerError> {
            let mut state = self.lock();
            state.specs.push(spec);
            state
                .queue
                .pop_front()
                .unwrap_or_else(|| Err(RunnerError::Spawn("no canned result".into())))
        }
    }

    /// Render a `--output-format json` envelope: `result` is the structured
    /// answer, also given as its JSON text in the `result` field.
    pub fn claude_json(result: Value, cost: f64) -> String {
        json!({
            "type": "result",
            "is_error": false,
            "result": result.to_string(),
            "structured_output": result,
            "total_cost_usd": cost,
        })
        .to_string()
    }
}
