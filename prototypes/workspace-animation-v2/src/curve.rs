//! GlideWM's cubic-bezier easing sampled at 1 ms steps and fitted as
//! piecewise cubic segments for DirectComposition timelines.
//!
//! DirectComposition animation segments are polynomials in seconds:
//! `f(t) = c0 + c1 t + c2 t² + c3 t³`, with `t` measured from the
//! segment's begin offset (the `AddCubic` shape), while GlideWM's four
//! values are Bézier control points. [`CurveFit`] bridges the two
//! representations:
//!
//! - [`CubicBezier`] is an exact port of
//!   `packages/wm/src/animation/bezier.rs` (Newton-Raphson with the same
//!   bisection fallback and epsilon),
//! - [`glide_progress_samples`] is the 1 ms reference of the curve `[0.22,
//!   1.0, 0.36, 1.0]` used by the production timeline,
//! - [`CurveFit`] fits adaptive cubic Hermite segments to the reference,
//!   continuous at every boundary with exact endpoints, and reports the
//!   maximum error per segment and overall, as progress and as pixels at
//!   the tested slide distance.

use std::time::Duration;

/// Iterations of the Newton-Raphson root find (production value).
const NEWTON_ITERATIONS: u32 = 8;

/// Iterations of the bisection fallback root find (production value).
const BISECTION_ITERATIONS: u32 = 32;

/// Precision of the root find (production value).
const SOLVE_EPSILON: f64 = 1e-7;

/// GlideWM's reference easing curve, `[0.22, 1.0, 0.36, 1.0]`.
pub const GLIDE_CURVE: CubicBezier =
  CubicBezier::new(0.22, 1.0, 0.36, 1.0);

/// Maximum number of fitted segments.
///
/// The fit stops refining at this cap even when the error target is not
/// met; [`CurveFit::cap_reached`] reports that case. Thirty-two segments
/// are far beyond what a smooth easing needs (the error falls by roughly
/// 16x per split), so hitting the cap means something is wrong rather than
/// merely slow.
pub const MAX_SEGMENTS: usize = 32;

/// Error target of the fit at the tested slide distance, in pixels.
pub const TARGET_ERROR_PX: f64 = 1.0;

/// Step of the dense error grid, in seconds (0.1 ms).
///
/// The 1 ms reference is coarser than this, so the reported maximum is a
/// bound on the error between reference samples too, not only at them.
const ERROR_GRID_S: f64 = 1e-4;

/// A cubic Bézier easing curve.
///
/// The curve runs from `(0, 0)` to `(1, 1)` with control points `(x1, y1)`
/// and `(x2, y2)`; `x` is the linear progress and `y` the eased value.
/// This is an exact port of the production type: same root find, same
/// iteration counts and same epsilon.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CubicBezier {
  /// X of the first control point.
  x1: f64,
  /// Y of the first control point.
  y1: f64,
  /// X of the second control point.
  x2: f64,
  /// Y of the second control point.
  y2: f64,
}

impl CubicBezier {
  /// Creates a curve from its control points.
  #[must_use]
  pub const fn new(x1: f64, y1: f64, x2: f64, y2: f64) -> Self {
    Self { x1, y1, x2, y2 }
  }

  /// Eased value at the given progress (`0.0` to `1.0`).
  ///
  /// Values outside the range are clamped to `0.0` / `1.0`. The eased
  /// value may overshoot beyond `1.0` for curves with `y` control points
  /// above `1.0`; callers that need a bounded value clamp the result.
  #[must_use]
  pub fn ease(&self, progress: f64) -> f64 {
    if progress <= 0.0 {
      return 0.0;
    }

    if progress >= 1.0 {
      return 1.0;
    }

    self.sample_y(self.solve_t(progress))
  }

  /// Slope of the eased value with respect to progress at `progress`.
  ///
  /// This is `dy/dx` of the curve, the derivative the piecewise fit needs
  /// for its Hermite endpoints. Values outside `0.0..=1.0` are clamped
  /// like [`CubicBezier::ease`]. Returns `0.0` when `x` is locally flat,
  /// where the slope is undefined.
  #[must_use]
  pub fn slope(&self, progress: f64) -> f64 {
    let t = if progress <= 0.0 {
      0.0
    } else if progress >= 1.0 {
      1.0
    } else {
      self.solve_t(progress)
    };

    let dx = self.sample_dx(t);
    if dx.abs() < f64::EPSILON {
      return 0.0;
    }

    self.sample_dy(t) / dx
  }

  /// Finds the curve parameter `t` at which `x(t) == progress`.
  ///
  /// Uses the same approach as browsers: a few Newton-Raphson iterations,
  /// with a bisection fallback for curves where the derivative is near
  /// zero.
  fn solve_t(&self, progress: f64) -> f64 {
    let mut t = progress;

    for _ in 0..NEWTON_ITERATIONS {
      let error = self.sample_x(t) - progress;

      if error.abs() < SOLVE_EPSILON {
        return t;
      }

      let derivative = self.sample_dx(t);

      if derivative.abs() < SOLVE_EPSILON {
        break;
      }

      t -= error / derivative;
    }

    let mut low = 0.0;
    let mut high = 1.0;
    let mut t = progress.clamp(0.0, 1.0);

    for _ in 0..BISECTION_ITERATIONS {
      let sampled = self.sample_x(t);

      if (sampled - progress).abs() < SOLVE_EPSILON {
        return t;
      }

      if sampled < progress {
        low = t;
      } else {
        high = t;
      }

      t = f64::midpoint(low, high);
    }

    t
  }

  /// Samples the curve's progress (`x`) at parameter `t`.
  fn sample_x(&self, t: f64) -> f64 {
    cubic_bezier(0.0, self.x1, self.x2, 1.0, t)
  }

  /// Samples the curve's eased value (`y`) at parameter `t`.
  fn sample_y(&self, t: f64) -> f64 {
    cubic_bezier(0.0, self.y1, self.y2, 1.0, t)
  }

  /// Samples the derivative of the curve's progress (`x`) at parameter
  /// `t`.
  fn sample_dx(&self, t: f64) -> f64 {
    cubic_bezier_derivative(0.0, self.x1, self.x2, 1.0, t)
  }

  /// Samples the derivative of the curve's eased value (`y`) at parameter
  /// `t`.
  fn sample_dy(&self, t: f64) -> f64 {
    cubic_bezier_derivative(0.0, self.y1, self.y2, 1.0, t)
  }
}

/// Evaluates a cubic Bézier with the given control points at parameter
/// `t`.
fn cubic_bezier(p0: f64, p1: f64, p2: f64, p3: f64, t: f64) -> f64 {
  let u = 1.0 - t;

  u * u * u * p0
    + 3.0 * u * u * t * p1
    + 3.0 * u * t * t * p2
    + t * t * t * p3
}

/// Evaluates the derivative of a cubic Bézier at parameter `t`.
fn cubic_bezier_derivative(
  p0: f64,
  p1: f64,
  p2: f64,
  p3: f64,
  t: f64,
) -> f64 {
  let u = 1.0 - t;

  3.0 * u * u * (p1 - p0)
    + 6.0 * u * t * (p2 - p1)
    + 3.0 * t * t * (p3 - p2)
}

/// Samples the eased progress of the reference curve at 1 ms steps.
///
/// Returns one sample per millisecond, inclusive of both endpoints, so a
/// 500 ms duration yields 501 values in `0.0..=1.0`. A duration that is
/// not a whole number of milliseconds gets one extra step for the
/// remainder; the last sample is always exactly `1.0`.
///
/// # Errors
///
/// Returns an error for a zero duration.
pub fn glide_progress_samples(
  duration: Duration,
) -> anyhow::Result<Vec<f64>> {
  anyhow::ensure!(
    !duration.is_zero(),
    "the slide duration must be positive"
  );

  let whole_ms = duration.as_millis();
  let has_fraction = duration.subsec_nanos() % 1_000_000 != 0;
  let steps = whole_ms + u128::from(has_fraction);
  let duration_ms = duration.as_secs_f64() * 1000.0;

  let samples = (0..=steps)
    .map(|step| {
      if step >= steps {
        // Exact endpoint, independent of floating-point division.
        return 1.0;
      }

      #[allow(clippy::cast_precision_loss)]
      let at_ms = step as f64;
      GLIDE_CURVE.ease(at_ms / duration_ms).clamp(0.0, 1.0)
    })
    .collect();

  Ok(samples)
}

/// One polynomial segment of a DirectComposition animation.
///
/// The segment evaluates `c0 + c1 τ + c2 τ² + c3 τ³` with
/// `τ = t - begin_s`, the argument convention of `AddCubic`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CubicSegment {
  /// Time at which the segment begins, in seconds from the animation
  /// start.
  pub begin_s: f64,
  /// Constant coefficient (the value at the segment start).
  pub c0: f32,
  /// Linear coefficient (value per second).
  pub c1: f32,
  /// Quadratic coefficient (value per second squared).
  pub c2: f32,
  /// Cubic coefficient (value per second cubed).
  pub c3: f32,
}

impl CubicSegment {
  /// Evaluates the segment at `time_s` seconds after the animation start.
  ///
  /// The coefficients are the `f32` values a DirectComposition animation
  /// receives, promoted to `f64` here, so the result is exactly what the
  /// compositor computes (up to its own `f32` arithmetic).
  #[must_use]
  pub fn evaluate(&self, time_s: f64) -> f64 {
    let tau = time_s - self.begin_s;
    f64::from(self.c0)
      + tau
        * (f64::from(self.c1)
          + tau * (f64::from(self.c2) + tau * f64::from(self.c3)))
  }

  /// Rescales the polynomial to an offset that runs from `from` to `to`.
  ///
  /// The fitted polynomial approximates the eased progress in `0.0..=1.0`;
  /// a visual offset is `from + (to - from) * progress`. Coefficients stay
  /// `f32` because that is what the animation receives.
  #[must_use]
  pub fn scaled(&self, from: f64, to: f64) -> Self {
    let delta = to - from;

    #[allow(clippy::cast_possible_truncation)]
    Self {
      begin_s: self.begin_s,
      c0: (from + delta * f64::from(self.c0)) as f32,
      c1: (delta * f64::from(self.c1)) as f32,
      c2: (delta * f64::from(self.c2)) as f32,
      c3: (delta * f64::from(self.c3)) as f32,
    }
  }
}

/// One fitted segment with its own error.
#[derive(Clone, Copy, Debug)]
pub struct FittedSegment {
  /// The polynomial.
  pub segment: CubicSegment,
  /// End of the segment, in seconds.
  pub end_s: f64,
  /// Largest absolute progress error inside the segment.
  pub max_error: f64,
  /// Equivalent pixel error at the fit's slide distance.
  pub max_error_px: f64,
  /// Time of the largest error, in seconds.
  pub max_error_at_s: f64,
}

/// Result of fitting piecewise cubic segments to the reference easing.
#[derive(Clone, Debug)]
pub struct CurveFit {
  /// Duration of the animation.
  pub duration: Duration,
  /// Slide distance the pixel errors are computed for.
  pub slide_distance_px: f64,
  /// Fitted segments, ordered by begin time; the first begins at `0`.
  pub segments: Vec<FittedSegment>,
  /// Largest progress error overall.
  pub max_error: f64,
  /// Largest progress error in the first 150 ms.
  pub max_error_first_150_ms: f64,
  /// Largest value jump between two segments at a boundary.
  pub max_boundary_jump: f64,
  /// Whether [`TARGET_ERROR_PX`] was met.
  pub met_target: bool,
  /// Whether [`MAX_SEGMENTS`] was reached (or refinement could not split
  /// further) before the target was met.
  pub cap_reached: bool,
}

/// Window of the early-motion error, which matters most for perceived
/// smoothness.
const EARLY_WINDOW: Duration = Duration::from_millis(150);

impl CurveFit {
  /// Fits piecewise cubic segments to `GLIDE_CURVE` over `duration`.
  ///
  /// Starts with one segment and splits the worst segment at its error
  /// peak until the error at `slide_distance_px` is at most
  /// [`TARGET_ERROR_PX`] or [`MAX_SEGMENTS`] is reached. Every segment is
  /// a cubic Hermite interpolant of the reference value at both ends,
  /// with monotonicity-limited slopes, so the piecewise curve is
  /// continuous in value at every boundary, monotone per segment and
  /// exact at `0` and `duration`.
  ///
  /// # Errors
  ///
  /// Returns an error for a zero duration or a non-positive slide
  /// distance.
  pub fn fit(
    duration: Duration,
    slide_distance_px: f64,
  ) -> anyhow::Result<Self> {
    anyhow::ensure!(
      !duration.is_zero(),
      "the slide duration must be positive"
    );
    anyhow::ensure!(
      slide_distance_px > 0.0,
      "the slide distance must be positive"
    );

    let duration_s = duration.as_secs_f64();
    let reference = |time_s: f64| reference_progress(duration, time_s);
    let reference_slope = |time_s: f64| reference_slope(duration, time_s);

    let mut boundaries = vec![0.0, duration_s];

    loop {
      let mut segments = Vec::with_capacity(boundaries.len() - 1);
      let mut worst: Option<(f64, f64)> = None;

      for pair in boundaries.windows(2) {
        let (begin, end) = (pair[0], pair[1]);
        let segment = hermite_segment(
          begin,
          end,
          reference(begin),
          reference_slope(begin),
          reference(end),
          reference_slope(end),
        );
        let (max_error, max_error_at_s) =
          segment_error(&segment, end, &reference, duration_s);

        segments.push(FittedSegment {
          segment,
          end_s: end,
          max_error,
          max_error_px: max_error * slide_distance_px,
          max_error_at_s,
        });

        if worst.is_none_or(|(error, _)| max_error > error) {
          worst = Some((max_error, max_error_at_s));
        }
      }

      let max_error = worst.map_or(0.0, |(error, _)| error);
      let met_target = max_error * slide_distance_px <= TARGET_ERROR_PX;

      if met_target {
        return Ok(assemble(duration, slide_distance_px, segments, false));
      }

      if segments.len() >= MAX_SEGMENTS {
        return Ok(assemble(duration, slide_distance_px, segments, true));
      }

      // Split the worst segment at its error peak. A peak on a boundary
      // (possible only through rounding) falls back to the segment
      // midpoint; when not even that separates the segment, the refinement
      // stops instead of inserting a zero-length segment.
      let Some(split) = choose_split(&boundaries, worst) else {
        return Ok(assemble(duration, slide_distance_px, segments, true));
      };
      boundaries.push(split);
      boundaries.sort_by(f64::total_cmp);
    }
  }

  /// Evaluates the fitted curve at `time_s` seconds.
  ///
  /// Times outside the animation are clamped to its endpoints, matching
  /// the tween's endpoint clamp.
  #[must_use]
  pub fn evaluate(&self, time_s: f64) -> f64 {
    let duration_s = self.duration.as_secs_f64();

    if time_s <= 0.0 {
      return self
        .segments
        .first()
        .map_or(0.0, |first| f64::from(first.segment.c0));
    }

    if time_s >= duration_s {
      return self
        .segments
        .last()
        .map_or(1.0, |last| last.segment.evaluate(duration_s));
    }

    self
      .segments
      .iter()
      .rev()
      .find(|fitted| fitted.segment.begin_s <= time_s)
      .map_or(0.0, |fitted| fitted.segment.evaluate(time_s))
  }

  /// Largest error of the fit against 1 ms reference samples.
  ///
  /// This is an independent check of the internal dense-grid error: it
  /// compares the public sample list with [`CurveFit::evaluate`].
  #[must_use]
  pub fn sample_error(&self, samples: &[f64]) -> Option<SampleError> {
    let duration_s = self.duration.as_secs_f64();

    samples
      .iter()
      .enumerate()
      .map(|(index, reference)| {
        #[allow(clippy::cast_precision_loss)]
        let time_s = (index as f64 * 0.001).min(duration_s);
        let fitted = self.evaluate(time_s);
        let error = (fitted - reference).abs();

        (index, error, *reference, fitted)
      })
      .max_by(|a, b| a.1.total_cmp(&b.1))
      .map(|(index, error, reference, fitted)| SampleError {
        at_ms: index,
        error,
        error_px: error * self.slide_distance_px,
        reference,
        fitted,
      })
  }

  /// Maximum error as an equivalent pixel offset.
  #[must_use]
  pub fn max_error_px(&self) -> f64 {
    self.max_error * self.slide_distance_px
  }

  /// Maximum early-window error as an equivalent pixel offset.
  #[must_use]
  pub fn max_error_first_150_ms_px(&self) -> f64 {
    self.max_error_first_150_ms * self.slide_distance_px
  }
}

/// Largest error of a 1 ms comparison.
#[derive(Clone, Copy, Debug)]
pub struct SampleError {
  /// Sample index, which equals the time in milliseconds.
  pub at_ms: usize,
  /// Absolute progress error.
  pub error: f64,
  /// Equivalent pixel error at the fit's slide distance.
  pub error_px: f64,
  /// Reference value at the sample.
  pub reference: f64,
  /// Fitted value at the sample.
  pub fitted: f64,
}

/// Reference easing value at `time_s` seconds.
fn reference_progress(duration: Duration, time_s: f64) -> f64 {
  let duration_s = duration.as_secs_f64();
  GLIDE_CURVE
    .ease((time_s / duration_s).clamp(0.0, 1.0))
    .clamp(0.0, 1.0)
}

/// Reference easing slope per second at `time_s` seconds.
fn reference_slope(duration: Duration, time_s: f64) -> f64 {
  let duration_s = duration.as_secs_f64();
  GLIDE_CURVE.slope((time_s / duration_s).clamp(0.0, 1.0)) / duration_s
}

/// Builds the final [`CurveFit`] from a fitted segment list.
fn assemble(
  duration: Duration,
  slide_distance_px: f64,
  segments: Vec<FittedSegment>,
  cap_reached: bool,
) -> CurveFit {
  let duration_s = duration.as_secs_f64();
  let reference = |time_s: f64| reference_progress(duration, time_s);

  let max_error = segments
    .iter()
    .map(|fitted| fitted.max_error)
    .fold(0.0, f64::max);
  let met_target = max_error * slide_distance_px <= TARGET_ERROR_PX;
  let max_boundary_jump = segments
    .windows(2)
    .map(|pair| {
      let at = pair[1].segment.begin_s;
      (pair[0].segment.evaluate(at) - f64::from(pair[1].segment.c0)).abs()
    })
    .fold(0.0, f64::max);

  CurveFit {
    duration,
    slide_distance_px,
    max_error_first_150_ms: max_error_in_window(
      &segments,
      &reference,
      EARLY_WINDOW.as_secs_f64().min(duration_s),
    ),
    segments,
    max_error,
    max_boundary_jump,
    met_target,
    cap_reached: cap_reached && !met_target,
  }
}

/// Picks the next split point of the adaptive fit.
///
/// Prefers the error peak of the worst segment; a peak on a boundary is
/// replaced by the segment midpoint. Returns `None` when the segment is
/// too small to split.
fn choose_split(
  boundaries: &[f64],
  worst: Option<(f64, f64)>,
) -> Option<f64> {
  let (_, at) = worst?;
  let index = boundaries
    .windows(2)
    .position(|pair| at >= pair[0] && at <= pair[1])
    .unwrap_or(0);
  let begin = *boundaries.get(index)?;
  let end = *boundaries.get(index + 1)?;

  let split = if at > begin && at < end {
    at
  } else {
    f64::midpoint(begin, end)
  };

  (split > begin && split < end).then_some(split)
}

/// Cubic Hermite interpolant of `(ya, da)` at `begin` and `(yb, db)` at
/// `end`, with values and slopes per second.
///
/// The slopes are limited with the Fritsch-Carlson conditions so the
/// segment is monotone whenever the endpoint values are ordered: without
/// the limiter a nearly flat tail can wiggle backwards by a fraction of an
/// `f32` unit, which would make the fitted progress decrease even though
/// the reference never does. Limiting only changes a slope in segments
/// where the raw Hermite would not be monotone; value continuity at the
/// boundaries is unaffected.
fn hermite_segment(
  begin: f64,
  end: f64,
  ya: f64,
  da: f64,
  yb: f64,
  db: f64,
) -> CubicSegment {
  let h = end - begin;
  let delta = (yb - ya) / h;

  let (da, db) = if delta == 0.0 {
    (0.0, 0.0)
  } else {
    let alpha = (da / delta).max(0.0);
    let beta = (db / delta).max(0.0);
    let norm = alpha * alpha + beta * beta;

    if norm > 9.0 {
      let tau = 3.0 / norm.sqrt();
      (tau * alpha * delta, tau * beta * delta)
    } else {
      (alpha * delta, beta * delta)
    }
  };

  #[allow(clippy::cast_possible_truncation)]
  CubicSegment {
    begin_s: begin,
    c0: ya as f32,
    c1: da as f32,
    c2: (3.0 * (yb - ya) / (h * h) - (2.0 * da + db) / h) as f32,
    c3: (2.0 * (ya - yb) / (h * h * h) + (da + db) / (h * h)) as f32,
  }
}

/// Largest error of one segment against `reference` on the dense grid.
///
/// Returns the error and the time it occurred at.
fn segment_error(
  segment: &CubicSegment,
  end_s: f64,
  reference: &impl Fn(f64) -> f64,
  duration_s: f64,
) -> (f64, f64) {
  let span = end_s - segment.begin_s;
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
  let steps = ((span / ERROR_GRID_S).ceil() as usize).clamp(2, 1_000_000);

  let mut max_error = 0.0;
  let mut max_at = segment.begin_s;

  for step in 0..=steps {
    #[allow(clippy::cast_precision_loss)]
    let time_s = (segment.begin_s + span * step as f64 / steps as f64)
      .min(duration_s);
    let error = (segment.evaluate(time_s) - reference(time_s)).abs();

    if error > max_error {
      max_error = error;
      max_at = time_s;
    }
  }

  (max_error, max_at)
}

/// Largest error of a set of segments inside `window_s`.
fn max_error_in_window(
  segments: &[FittedSegment],
  reference: &impl Fn(f64) -> f64,
  window_s: f64,
) -> f64 {
  let mut max_error = 0.0_f64;

  for fitted in segments {
    if fitted.segment.begin_s >= window_s {
      break;
    }

    let end = fitted.end_s.min(window_s);
    let span = end - fitted.segment.begin_s;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let steps =
      ((span / ERROR_GRID_S).ceil() as usize).clamp(1, 1_000_000);

    for step in 0..=steps {
      #[allow(clippy::cast_precision_loss)]
      let time_s =
        fitted.segment.begin_s + span * step as f64 / steps as f64;
      max_error = max_error
        .max((fitted.segment.evaluate(time_s) - reference(time_s)).abs());
    }
  }

  max_error
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Independent reference: bisection on `x(t)` with many iterations.
  fn reference_ease(progress: f64) -> f64 {
    if progress <= 0.0 {
      return 0.0;
    }
    if progress >= 1.0 {
      return 1.0;
    }

    let mut low = 0.0;
    let mut high = 1.0;
    for _ in 0..200 {
      let t = f64::midpoint(low, high);
      if cubic_bezier(0.0, GLIDE_CURVE.x1, GLIDE_CURVE.x2, 1.0, t)
        < progress
      {
        low = t;
      } else {
        high = t;
      }
    }

    let t = f64::midpoint(low, high);
    cubic_bezier(0.0, GLIDE_CURVE.y1, GLIDE_CURVE.y2, 1.0, t)
  }

  #[test]
  fn ease_matches_an_independent_solver() {
    for step in 0..=100 {
      let progress = f64::from(step) / 100.0;
      let expected = reference_ease(progress);

      // The production solver stops at `SOLVE_EPSILON` on x, which the
      // slope can magnify to about 5e-7 in y; 1e-6 is the honest bound.
      assert!(
        (GLIDE_CURVE.ease(progress) - expected).abs() < 1e-6,
        "ease({progress}) = {}, expected {expected}",
        GLIDE_CURVE.ease(progress)
      );
    }
  }

  #[test]
  fn ease_clamps_outside_the_unit_interval() {
    assert_eq!(GLIDE_CURVE.ease(-0.5), 0.0);
    assert_eq!(GLIDE_CURVE.ease(0.0), 0.0);
    assert_eq!(GLIDE_CURVE.ease(1.0), 1.0);
    assert_eq!(GLIDE_CURVE.ease(1.5), 1.0);
  }

  #[test]
  fn samples_include_both_endpoints_at_1ms() {
    let samples =
      glide_progress_samples(Duration::from_millis(500)).unwrap();

    assert_eq!(samples.len(), 501);
    assert_eq!(samples.first().copied(), Some(0.0));
    assert_eq!(samples.last().copied(), Some(1.0));
    assert!(samples.iter().all(|value| (0.0..=1.0).contains(value)));
  }

  #[test]
  fn samples_are_monotonic() {
    let samples =
      glide_progress_samples(Duration::from_millis(500)).unwrap();

    for pair in samples.windows(2) {
      assert!(pair[1] >= pair[0], "not monotonic: {pair:?}");
    }
  }

  #[test]
  fn sample_count_scales_with_duration() {
    assert_eq!(
      glide_progress_samples(Duration::from_millis(1))
        .unwrap()
        .len(),
      2
    );
    assert_eq!(
      glide_progress_samples(Duration::from_millis(16))
        .unwrap()
        .len(),
      17
    );
    // A fractional remainder gets one extra step whose value is the
    // endpoint.
    let fractional =
      glide_progress_samples(Duration::from_micros(1500)).unwrap();
    assert_eq!(fractional.len(), 3);
    assert_eq!(fractional.last().copied(), Some(1.0));
  }

  #[test]
  fn zero_duration_is_rejected() {
    assert!(glide_progress_samples(Duration::ZERO).is_err());
    assert!(CurveFit::fit(Duration::ZERO, 1984.0).is_err());
  }

  #[test]
  fn fit_meets_the_pixel_target_at_500ms() {
    let fit = CurveFit::fit(Duration::from_millis(500), 1984.0).unwrap();

    assert!(
      fit.met_target,
      "segment count {} did not reach the target: {} px",
      fit.segments.len(),
      fit.max_error_px()
    );
    assert!(!fit.cap_reached);
    assert!(fit.segments.len() >= 2, "one segment should not be enough");
    assert!(fit.segments.len() <= MAX_SEGMENTS);
    assert!(fit.max_error_px() <= TARGET_ERROR_PX);
    assert!(fit.max_error_first_150_ms_px() <= TARGET_ERROR_PX);
  }

  #[test]
  fn fit_endpoints_are_exact() {
    let fit = CurveFit::fit(Duration::from_millis(500), 1984.0).unwrap();

    assert_eq!(f64::from(fit.segments[0].segment.c0), 0.0);
    assert!(
      (fit.evaluate(0.5) - 1.0).abs() < 1e-6,
      "endpoint {}",
      fit.evaluate(0.5)
    );
  }

  #[test]
  fn fit_is_monotonic() {
    // The fir is monotone per segment by construction (the Hermite slopes
    // are Fritsch-Carlson limited), so only `f32` coefficient rounding is
    // left: the tolerance is the `f32` spacing of the eased value near
    // 1.0, which the compositor itself cannot resolve.
    const F32_PROGRESS_RESOLUTION: f64 = 1.2e-7;

    let fit = CurveFit::fit(Duration::from_millis(500), 1984.0).unwrap();
    let mut previous = f64::NEG_INFINITY;

    for step in 0..=5000 {
      let value = fit.evaluate(f64::from(step) * 0.0001);
      assert!(
        value >= previous - F32_PROGRESS_RESOLUTION,
        "fit decreased at {} ms: {value} < {previous}",
        f64::from(step) * 0.1
      );
      previous = previous.max(value);
    }
  }

  #[test]
  fn fit_segments_are_ordered_and_continuous() {
    let fit = CurveFit::fit(Duration::from_millis(500), 1984.0).unwrap();

    assert_eq!(fit.segments[0].segment.begin_s, 0.0);
    assert_eq!(fit.segments.last().unwrap().end_s, 0.5);

    for pair in fit.segments.windows(2) {
      assert!(pair[1].segment.begin_s > pair[0].segment.begin_s);
      assert_eq!(pair[0].end_s, pair[1].segment.begin_s);
    }

    assert!(fit.max_boundary_jump < 1e-6, "{}", fit.max_boundary_jump);
  }

  #[test]
  fn fit_sample_error_is_within_the_dense_error() {
    let fit = CurveFit::fit(Duration::from_millis(500), 1984.0).unwrap();
    let samples =
      glide_progress_samples(Duration::from_millis(500)).unwrap();
    let sample = fit.sample_error(&samples).unwrap();

    // The 1 ms grid is a subset of the dense grid, so its maximum cannot
    // exceed the reported dense maximum (beyond f32 evaluation noise).
    assert!(
      sample.error <= fit.max_error + 1e-6,
      "sample error {} > dense error {}",
      sample.error,
      fit.max_error
    );
  }

  #[test]
  fn fit_works_for_a_short_duration() {
    let fit = CurveFit::fit(Duration::from_millis(1), 1984.0).unwrap();

    assert!((fit.evaluate(0.0)).abs() < 1e-6);
    assert!((fit.evaluate(0.001) - 1.0).abs() < 1e-5);
  }

  #[test]
  fn scaled_segment_runs_from_from_to_to() {
    let fit = CurveFit::fit(Duration::from_millis(500), 1984.0).unwrap();
    let first = fit.segments[0].segment;
    let last = fit.segments.last().unwrap().segment;

    let scaled = first.scaled(1984.0, 0.0);
    assert!((f64::from(scaled.c0) - 1984.0).abs() < 0.01);

    let at_end = last.scaled(1984.0, 0.0).evaluate(0.5);
    assert!(at_end.abs() < 0.01, "scaled endpoint {at_end}");
  }

  #[test]
  fn split_choice_never_inserts_a_duplicate_boundary() {
    // An error peak on a boundary falls back to the midpoint.
    assert_eq!(choose_split(&[0.0, 0.5], Some((0.1, 0.0))), Some(0.25));
    assert_eq!(choose_split(&[0.0, 0.5], Some((0.1, 0.5))), Some(0.25));
    // An interior peak is used as is.
    assert_eq!(choose_split(&[0.0, 0.5], Some((0.1, 0.2))), Some(0.2));
    // No worst segment, no split.
    assert_eq!(choose_split(&[0.0, 0.5], None), None);
    // Adjacent floats cannot be separated.
    assert_eq!(
      choose_split(&[0.0, f64::from_bits(1)], Some((0.1, 0.0))),
      None
    );
  }
}
