//! Scenario A: measure the existing live-thumbnail path.
//!
//! FILL by the A agent. The run traces one switch from command acceptance
//! to the first visibly displaced frame, with per-window settle reasons
//! and the submission cost of every tick.

use serde_json::{json, Value};

use super::Options;
use crate::report::Environment;

/// Runs scenario A.
///
/// Returns the JSON payload consumed by
/// [`crate::report::Report::from_payload`].
///
/// FILL by the A agent.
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
