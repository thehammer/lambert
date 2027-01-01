//! Settings the host fills from its own configuration.
//!
//! There is deliberately no root path here: where the tree lives is the
//! host's decision.

use serde::{Deserialize, Serialize};

/// The host's settings. The host fills this from its own config; every field has a
/// default, so an empty table deserialises to [`LambertSettings::default`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LambertSettings {
    pub framer_model: String,
    pub framer_step_budget_usd: f64,
    pub framer_run_budget_usd: f64,
    pub framer_parallel_steps: usize,
    pub framer_context_threshold_tokens: u64,
    pub job_plan: JobPlanSettings,
}

/// What `lambert.job_plan` writes that the tree does not say. The host fills
/// these; Lambert does not interpret `suggested_config`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobPlanSettings {
    /// Repository name for the plan's Target section.
    pub repo: String,
    /// Base branch, for example `main`.
    pub base_branch: String,
    /// Put before the suggested branch name.
    pub branch_prefix: String,
    /// Where plans are written, relative to the tree's root.
    pub plans_dir: String,
    /// Standing rules, one bullet each.
    pub rules: Vec<String>,
    /// YAML text, copied into the plan unchanged.
    pub suggested_config: String,
}

impl Default for JobPlanSettings {
    fn default() -> Self {
        Self {
            repo: String::new(),
            base_branch: String::new(),
            branch_prefix: "feat/".to_string(),
            plans_dir: ".claude/plans".to_string(),
            rules: Vec::new(),
            suggested_config: String::new(),
        }
    }
}

impl Default for LambertSettings {
    fn default() -> Self {
        Self {
            framer_model: "opus".to_string(),
            framer_step_budget_usd: 2.0,
            framer_run_budget_usd: 25.0,
            framer_parallel_steps: 3,
            framer_context_threshold_tokens: 80_000,
            job_plan: JobPlanSettings::default(),
        }
    }
}
