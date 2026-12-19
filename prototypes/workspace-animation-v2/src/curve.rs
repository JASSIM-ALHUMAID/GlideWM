//! GlideWM's cubic-bezier easing sampled at 1 ms steps.
//!
//! FILL by the C0 agent. The reference curve is `[0.22, 1.0, 0.36, 1.0]`
//! (`packages/wm/src/animation/bezier.rs`); C0 compares the
//! DirectComposition cubic segments against this sampling at the tested
//! slide duration.

use std::time::Duration;

/// Samples the eased progress of the reference curve at 1 ms steps.
///
/// Returns one sample per millisecond, inclusive of both endpoints, so a
/// 500 ms duration yields 501 values in `0.0..=1.0`.
///
/// FILL by the C0 agent.
///
/// # Errors
///
/// The stub always fails; the real implementation only fails on invalid
/// input (e.g. a zero duration).
pub fn glide_progress_samples(
  _duration: Duration,
) -> anyhow::Result<Vec<f64>> {
  anyhow::bail!("curve::glide_progress_samples is not implemented yet (FILL by C0 agent)")
}
