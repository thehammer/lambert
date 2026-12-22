//! Settings the host fills from its own configuration.
//!
//! There is deliberately no root path here: where the tree lives is the
//! host's decision.

use serde::{Deserialize, Serialize};

/// Framer settings. The host fills this from its own config; every field has a
/// default, so an empty table deserialises to [`LambertSettings::default`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LambertSettings {
    pub framer_model: String,
    pub framer_step_budget_usd: f64,
    pub framer_run_budget_usd: f64,
    pub framer_parallel_steps: usize,
    pub framer_context_threshold_tokens: u64,
}

impl Default for LambertSettings {
    fn default() -> Self {
        Self {
            framer_model: "opus".to_string(),
            framer_step_budget_usd: 2.0,
            framer_run_budget_usd: 25.0,
            framer_parallel_steps: 3,
            framer_context_threshold_tokens: 80_000,
        }
    }
}
