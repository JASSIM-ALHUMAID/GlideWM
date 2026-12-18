//! Timing and statistics utilities.

use std::mem::size_of;

use serde_json::{json, Value};
use windows::Win32::{
  Foundation::{FILETIME, HANDLE},
  System::{
    Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
    Threading::{GetCurrentProcess, GetProcessTimes},
  },
};

/// High-resolution clock based on `QueryPerformanceCounter`.
pub struct Qpc {
  frequency: f64,
}

impl Qpc {
  /// Reads the counter frequency once.
  pub fn new() -> Result<Self, String> {
    let mut frequency = 0_i64;
    // SAFETY: `frequency` is a valid writable i64.
    unsafe { QueryPerformanceFrequency(&raw mut frequency) }
      .map_err(|err| format!("QueryPerformanceFrequency: {err}"))?;
    Ok(Self {
      frequency: frequency as f64,
    })
  }

  /// Current time in seconds.
  #[must_use]
  pub fn now(&self) -> f64 {
    let mut counter = 0_i64;
    // SAFETY: `counter` is a valid writable i64.
    unsafe {
      let _ = QueryPerformanceCounter(&raw mut counter);
    }
    counter as f64 / self.frequency
  }
}

/// CPU time of the current process (kernel + user), in seconds.
#[must_use]
pub fn cpu_seconds() -> f64 {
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

/// Size of a `FILETIME` in bytes, kept for documentation of the API call.
#[allow(dead_code)]
const _FILETIME_SIZE: usize = size_of::<FILETIME>();

/// Handle marker to keep the process handle import meaningful.
#[allow(dead_code)]
fn _process_marker() -> HANDLE {
  HANDLE::default()
}

/// Summary of one metric series.
#[must_use]
pub fn summarize(values: &[f64]) -> Value {
  if values.is_empty() {
    return json!({ "count": 0 });
  }

  let mut sorted = values.to_vec();
  sorted.sort_by(f64::total_cmp);

  let count = sorted.len();
  let median = sorted[count / 2];
  let p95 = sorted[((count as f64 * 0.95) as usize).min(count - 1)];
  let maximum = sorted[count - 1];
  let mean = sorted.iter().sum::<f64>() / count as f64;

  json!({
    "count": count,
    "mean": round(mean),
    "median": round(median),
    "p95": round(p95),
    "max": round(maximum),
    "over_25ms": sorted.iter().filter(|v| **v > 25.0).count(),
    "over_33_3ms": sorted.iter().filter(|v| **v > 33.3).count(),
  })
}

/// Rounds to three decimals for compact, stable output.
#[must_use]
pub fn round(value: f64) -> f64 {
  (value * 1000.0).round() / 1000.0
}
