//! Scenario C1: capture a real outgoing workspace.
//!
//! FILL by the C1 agent. The run takes one clean DXGI Desktop Duplication
//! image on departure, copies it on the GPU before releasing the frame and
//! presents it through the composition surface. Capture timing, first
//! usable frame and first presentation are measured separately.

use serde_json::{json, Value};

use super::Options;
use crate::report::Environment;

/// Runs scenario C1.
///
/// Returns the JSON payload consumed by
/// [`crate::report::Report::from_payload`].
///
/// FILL by the C1 agent.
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
