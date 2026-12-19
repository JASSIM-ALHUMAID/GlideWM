//! Scenario C0: animate two generated GPU snapshots.
//!
//! FILL by the C0 agent. The run draws two distinct synthetic workspaces
//! into GlideWM-owned GPU resources and compares per-frame offset updates
//! with a compositor-driven timeline, using the 1 ms reference samples
//! from [`crate::curve`].

use serde_json::{json, Value};

use super::Options;
use crate::report::Environment;

/// Runs scenario C0.
///
/// Returns the JSON payload consumed by
/// [`crate::report::Report::from_payload`].
///
/// FILL by the C0 agent.
///
/// # Errors
///
/// The stub never fails; the real implementation returns errors for setup
/// or measurement failures.
pub fn run(
  _options: &Options,
  _environment: &Environment,
) -> anyhow::Result<Value> {
  Ok(json!({ "status": "not_implemented" }))
}
