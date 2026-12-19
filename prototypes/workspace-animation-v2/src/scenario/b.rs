//! Scenario B: move two live-thumbnail host windows.
//!
//! FILL by the B agent. The run registers the foreign fixtures on an
//! outgoing and an incoming host, moves both hosts with one batched window
//! position update per tick and verifies monitor clipping.

use serde_json::{json, Value};

use super::Options;
use crate::report::Environment;

/// Runs scenario B.
///
/// Returns the JSON payload consumed by
/// [`crate::report::Report::from_payload`].
///
/// FILL by the B agent.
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
