//! Timing and statistics utilities.
//!
//! Every measurement uses `QueryPerformanceCounter`, the same monotonic
//! clock GlideWM's animation timeline is driven by, so probe timings and
//! WM timings share one time base. Statistics use nearest-rank
//! percentiles: no interpolation, so every reported value is an actually
//! measured sample.

use std::time::Duration;

use serde::Serialize;
use windows::Win32::{
  Foundation::FILETIME,
  System::{
    Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
    Threading::{GetCurrentProcess, GetProcessTimes},
  },
};

/// Interval above which a frame gap is counted as late, in milliseconds
/// (one 60 Hz refresh is about 16.7 ms).
pub const LATE_25_MS: f64 = 25.0;

/// Interval above which a frame gap is counted as dropped, in milliseconds
/// (two 60 Hz refreshes).
pub const LATE_33_MS: f64 = 33.3;

/// A `QueryPerformanceCounter` timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct QpcTick(i64);

impl QpcTick {
  /// Raw counter value.
  #[must_use]
  pub const fn ticks(self) -> i64 {
    self.0
  }
}

/// Monotonic clock backed by `QueryPerformanceCounter`.
#[derive(Clone, Copy, Debug)]
pub struct Qpc {
  frequency: i64,
}

impl Qpc {
  /// Reads the counter frequency once.
  ///
  /// # Errors
  ///
  /// Returns an error if the frequency cannot be queried or is not
  /// positive.
  pub fn new() -> anyhow::Result<Self> {
    let mut frequency = 0_i64;
    // SAFETY: `frequency` is a valid writable `i64`.
    unsafe { QueryPerformanceFrequency(&raw mut frequency) }.map_err(
      |err| anyhow::anyhow!("QueryPerformanceFrequency: {err}"),
    )?;
    anyhow::ensure!(
      frequency > 0,
      "QueryPerformanceFrequency returned {frequency}"
    );
    Ok(Self { frequency })
  }

  /// Current timestamp.
  #[must_use]
  pub fn now(&self) -> QpcTick {
    let mut counter = 0_i64;
    // SAFETY: `counter` is a valid writable `i64`.
    unsafe {
      let _ = QueryPerformanceCounter(&raw mut counter);
    }
    QpcTick(counter)
  }

  /// Milliseconds between two timestamps.
  #[must_use]
  pub fn ms_between(&self, start: QpcTick, end: QpcTick) -> f64 {
    (end.0 - start.0) as f64 * 1000.0 / self.frequency as f64
  }

  /// Milliseconds elapsed since `start`.
  #[must_use]
  pub fn elapsed_ms(&self, start: QpcTick) -> f64 {
    self.ms_between(start, self.now())
  }

  /// Time elapsed since `start`, rounded to the clock's resolution.
  #[must_use]
  pub fn elapsed(&self, start: QpcTick) -> Duration {
    Duration::from_secs_f64(self.elapsed_ms(start) / 1000.0)
  }
}

/// CPU time of the current process (kernel + user), in seconds.
///
/// The Windows process-time counters tick at 15.625 ms, so a single switch
/// is usually below one quantum; aggregate over many switches before
/// drawing conclusions.
#[must_use]
pub fn process_cpu_seconds() -> f64 {
  let mut creation = FILETIME::default();
  let mut exit = FILETIME::default();
  let mut kernel = FILETIME::default();
  let mut user = FILETIME::default();

  // SAFETY: All four out-pointers are valid writable `FILETIME`s.
  let result = unsafe {
    GetProcessTimes(
      GetCurrentProcess(),
      &raw mut creation,
      &raw mut exit,
      &raw mut kernel,
      &raw mut user,
    )
  };

  if result.is_err() {
    return 0.0;
  }

  (filetime_100ns(kernel) + filetime_100ns(user)) as f64 / 1e7
}

/// Converts a `FILETIME` into 100 ns ticks.
fn filetime_100ns(time: FILETIME) -> u64 {
  (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// Summary of one metric series, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Stats {
  /// 50th percentile.
  pub median: f64,
  /// 95th percentile.
  pub p95: f64,
  /// 99th percentile.
  pub p99: f64,
  /// Largest sample.
  pub max: f64,
  /// Samples above [`LATE_25_MS`].
  pub count_gt_25ms: usize,
  /// Samples above [`LATE_33_MS`].
  pub count_gt_33ms: usize,
  /// Number of samples.
  pub n: usize,
}

impl Stats {
  /// Summarizes `samples`.
  ///
  /// Returns `None` for an empty series; an all-zero summary would be
  /// indistinguishable from a real measurement of zero.
  #[must_use]
  pub fn from_samples(samples: &[f64]) -> Option<Self> {
    if samples.is_empty() {
      return None;
    }

    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);

    Some(Self {
      median: percentile(&sorted, 0.5),
      p95: percentile(&sorted, 0.95),
      p99: percentile(&sorted, 0.99),
      max: sorted[sorted.len() - 1],
      count_gt_25ms: sorted
        .iter()
        .filter(|value| **value > LATE_25_MS)
        .count(),
      count_gt_33ms: sorted
        .iter()
        .filter(|value| **value > LATE_33_MS)
        .count(),
      n: sorted.len(),
    })
  }
}

/// Nearest-rank percentile of an ascending slice.
///
/// The rank is `ceil(fraction * n)`, clamped to `1..=n`, so the result is
/// always one of the samples.
fn percentile(sorted: &[f64], fraction: f64) -> f64 {
  debug_assert!(!sorted.is_empty());

  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
  let rank = (fraction * sorted.len() as f64).ceil() as usize;

  sorted[rank.clamp(1, sorted.len()) - 1]
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn empty_series_has_no_stats() {
    assert!(Stats::from_samples(&[]).is_none());
  }

  #[test]
  fn percentiles_are_nearest_rank() {
    let samples: Vec<f64> = (1..=100).map(f64::from).collect();
    let stats = Stats::from_samples(&samples).unwrap();

    assert_eq!(stats.n, 100);
    assert_eq!(stats.median, 50.0);
    assert_eq!(stats.p95, 95.0);
    assert_eq!(stats.p99, 99.0);
    assert_eq!(stats.max, 100.0);
  }

  #[test]
  fn samples_are_sorted_before_summarizing() {
    let stats = Stats::from_samples(&[30.0, 10.0, 20.0]).unwrap();

    assert_eq!(stats.median, 20.0);
    assert_eq!(stats.p95, 30.0);
    assert_eq!(stats.max, 30.0);
  }

  #[test]
  fn late_frames_are_counted_at_both_thresholds() {
    let stats = Stats::from_samples(&[
      10.0, LATE_25_MS, 25.1, LATE_33_MS, 33.4, 40.0,
    ])
    .unwrap();

    // Exactly 25.0 is not "above 25"; exactly 33.3 is not "above 33.3".
    assert_eq!(stats.count_gt_25ms, 4);
    assert_eq!(stats.count_gt_33ms, 2);
  }

  #[test]
  fn single_sample_is_every_percentile() {
    let stats = Stats::from_samples(&[16.7]).unwrap();

    assert_eq!(stats.median, 16.7);
    assert_eq!(stats.p95, 16.7);
    assert_eq!(stats.p99, 16.7);
    assert_eq!(stats.max, 16.7);
    assert_eq!(stats.n, 1);
  }

  #[test]
  fn qpc_elapsed_is_non_negative_and_ordered() {
    let qpc = Qpc::new().unwrap();
    let start = qpc.now();
    std::thread::sleep(Duration::from_millis(1));
    let end = qpc.now();

    assert!(end >= start);
    assert!(qpc.ms_between(start, end) >= 0.0);
    assert!(qpc.elapsed_ms(start) >= 0.0);
  }
}
