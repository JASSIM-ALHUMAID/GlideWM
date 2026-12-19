//! Scenario C2: snapshot cache behavior.
//!
//! FILL by the C2 agent. The run exercises hits, misses, age limits,
//! invalidation, the byte budget and stale-frame rejection, and reports
//! fallbacks by reason.

use serde_json::{json, Value};

use super::Options;
use crate::report::Environment;

/// Runs the cache scenario.
///
/// Returns the JSON payload consumed by
/// [`crate::report::Report::from_payload`].
///
/// FILL by the C2 agent.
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
