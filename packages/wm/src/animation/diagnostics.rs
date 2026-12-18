//! Opt-in timing diagnostics for animation groups.
//!
//! Disabled by default. When `GLIDEWM_ANIMATION_DIAGNOSTICS` is set, every
//! animation group (the animations begun by one sync pass) is summarized
//! with its preparation, startup, steady-state and cleanup timings. The
//! summaries are formatted and written to `~/.glidewm/animation.log` by a
//! background thread, so the worker's frame loop only appends numbers to
//! pre-reserved buffers.
//!
//! The worker's ticks are not confirmed displayed frames: intervals are
//! measured between completed waits for the compositor, and missed
//! refreshes are an estimate derived from the refresh period.
//!
//! Summaries contain counts and durations only. Window handles, titles and
//! container IDs are never logged.

use std::{
  collections::{BTreeMap, HashMap},
  fs::{self, File, OpenOptions},
  io::{BufWriter, Write},
  path::{Path, PathBuf},
  sync::{
    atomic::{AtomicU64, Ordering},
    mpsc::{self, Receiver, SyncSender, TrySendError},
    Arc,
  },
  thread,
  time::{Duration, Instant},
};

/// Environment variable that enables animation diagnostics.
#[cfg_attr(test, allow(dead_code))]
const ENABLE_VAR: &str = "GLIDEWM_ANIMATION_DIAGNOSTICS";

/// Environment variable that overrides where summaries are written.
#[cfg_attr(test, allow(dead_code))]
const FILE_VAR: &str = "GLIDEWM_ANIMATION_DIAGNOSTICS_FILE";

/// Maximum number of frame samples kept per group. Further samples are
/// still counted, but not kept, so a long animation can't grow the
/// buffer.
const MAX_FRAME_SAMPLES: usize = 512;

/// Capacity reserved for the frame samples of a group, so that recording
/// frames doesn't allocate.
const FRAME_SAMPLE_CAPACITY: usize = MAX_FRAME_SAMPLES;

/// Maximum number of per-window settle samples kept per group.
const MAX_SETTLE_SAMPLES: usize = 256;

/// Size at which the log is rotated to `<file>.old`.
const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// Number of summaries that can be queued for the writer thread.
const SUMMARY_QUEUE: usize = 64;

/// Counters that a thumbnail backend reports for diagnostics.
#[derive(Clone, Copy, Debug, Default)]
pub struct BackendDiagnostics {
  /// Number of times backend resources (e.g. the overlay) were created.
  pub resource_creations: u64,

  /// Number of frames where waiting for the compositor failed.
  pub flush_failures: u64,

  /// Refresh period of the compositor, if it's known.
  pub refresh_period: Option<Duration>,
}

/// Why an animation ended, for the cleanup metrics.
#[derive(Clone, Copy, Debug)]
pub enum EndReason {
  /// The animation played to its end.
  Finished,

  /// The animation was cancelled by the main thread.
  Cancelled,

  /// The animation was replaced by a new one for the same window.
  Replaced,

  /// The animation couldn't continue and was aborted.
  Aborted(&'static str),
}

/// A per-window settle sample.
#[derive(Clone, Copy, Debug)]
struct SettleSample {
  elapsed: Duration,
  timed_out: bool,
}

/// Measurements of one animation group.
#[derive(Debug)]
struct GroupRecord {
  group: u64,

  /// Number of animations that were begun for the group.
  windows: u32,

  /// Animations of the group that are still in flight.
  in_flight: u32,

  // Preparation.
  command_at: Option<Instant>,
  received_at: Option<Instant>,
  overlay_created: Option<bool>,
  registrations: u32,
  registration_time: Duration,
  cover_drawn_at: Option<Instant>,
  cover_acked_at: Option<Instant>,
  released_at: Option<Instant>,
  settle_samples: Vec<SettleSample>,

  // Startup.
  tween_started_at: Option<Instant>,
  first_move_at: Option<Instant>,

  // Steady state.
  ticks: u32,
  intervals: Vec<f64>,
  flush_waits: Vec<f64>,
  tick_times: Vec<f64>,
  flush_failures: u64,

  // Cleanup.
  tween_finished_at: Option<Instant>,
  removed_at: Option<Instant>,
  retargets: u32,
  cancellations: u32,
  aborts: u32,
  timeouts: BTreeMap<&'static str, u32>,

  // Restacking.
  restacks: u32,
  restack_time: Duration,
  reregistrations: u32,
}

impl GroupRecord {
  /// Creates the record of a group whose first animation was received.
  fn new(group: u64, first: Instant) -> Self {
    Self {
      group,
      windows: 0,
      in_flight: 0,
      command_at: None,
      received_at: Some(first),
      overlay_created: None,
      registrations: 0,
      registration_time: Duration::ZERO,
      cover_drawn_at: None,
      cover_acked_at: None,
      released_at: None,
      settle_samples: Vec::new(),
      tween_started_at: None,
      first_move_at: None,
      ticks: 0,
      intervals: Vec::with_capacity(FRAME_SAMPLE_CAPACITY),
      flush_waits: Vec::with_capacity(FRAME_SAMPLE_CAPACITY),
      tick_times: Vec::with_capacity(FRAME_SAMPLE_CAPACITY),
      flush_failures: 0,
      tween_finished_at: None,
      removed_at: None,
      retargets: 0,
      cancellations: 0,
      aborts: 0,
      timeouts: BTreeMap::new(),
      restacks: 0,
      restack_time: Duration::ZERO,
      reregistrations: 0,
    }
  }

  /// Records a frame of the worker, if there's room for its samples.
  fn record_frame(
    &mut self,
    interval: Duration,
    flush: Duration,
    tick: Duration,
  ) {
    self.ticks += 1;

    if self.intervals.len() >= MAX_FRAME_SAMPLES {
      return;
    }

    self.intervals.push(millis(interval));
    self.flush_waits.push(millis(flush));
    self.tick_times.push(millis(tick));
  }

  /// Count of the timeout with the given reason.
  fn add_timeout(&mut self, reason: &'static str) {
    *self.timeouts.entry(reason).or_insert(0) += 1;
  }
}

/// Milliseconds of a duration, as a sample.
fn millis(duration: Duration) -> f64 {
  duration.as_secs_f64() * 1000.0
}

/// Minimum, median, p95, p99 and maximum of samples.
fn percentiles(samples: &[f64]) -> (f64, f64, f64, f64, f64) {
  if samples.is_empty() {
    return (f64::NAN, f64::NAN, f64::NAN, f64::NAN, f64::NAN);
  }

  let mut sorted = samples.to_vec();
  sorted
    .sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

  let at = |percent: usize| sorted[(sorted.len() - 1) * percent / 100];

  (sorted[0], at(50), at(95), at(99), sorted[sorted.len() - 1])
}

/// A finished group summary, queued for the writer thread.
#[derive(Debug)]
pub struct GroupSummary {
  record: GroupRecord,

  /// Summaries dropped because the queue was full before this one.
  dropped_before: u64,

  /// Estimated refresh period the missed refresh count is based on.
  refresh: Option<Duration>,
}

impl GroupSummary {
  /// One-line-per-section rendering of the summary.
  #[allow(clippy::too_many_lines)]
  pub(crate) fn format(&self) -> String {
    let record = &self.record;

    let start = record.command_at.or(record.received_at);
    let total = match (start, record.removed_at) {
      (Some(start), Some(removed)) => {
        millis(removed.saturating_duration_since(start))
      }
      _ => f64::NAN,
    };

    let elapsed = |at: Option<Instant>| match (start, at) {
      (Some(start), Some(at)) => {
        format!("{:.1}", millis(at.saturating_duration_since(start)))
      }
      _ => "-".to_string(),
    };

    let delta = |later: Option<Instant>, earlier: Option<Instant>| match (
      later, earlier,
    ) {
      (Some(later), Some(earlier)) => {
        format!("{:.1}", millis(later.saturating_duration_since(earlier)))
      }
      _ => "-".to_string(),
    };

    let settle = if record.settle_samples.is_empty() {
      "-".to_string()
    } else {
      record
        .settle_samples
        .iter()
        .map(|sample| {
          format!(
            "{:.1}{}",
            millis(sample.elapsed),
            if sample.timed_out { "!" } else { "" }
          )
        })
        .collect::<Vec<_>>()
        .join(",")
    };

    let (i_min, i_p50, i_p95, i_p99, i_max) =
      percentiles(&record.intervals);
    let (_, f_p50, f_p95, _, f_max) = percentiles(&record.flush_waits);
    let (_, t_p50, t_p95, _, t_max) = percentiles(&record.tick_times);

    let missed = match self.refresh {
      Some(refresh) if refresh.as_secs_f64() > 0.0 => record
        .intervals
        .iter()
        .map(|interval| {
          ((interval / millis(refresh)).round() - 1.0).max(0.0)
        })
        .sum::<f64>(),
      _ => 0.0,
    };

    let timeouts = if record.timeouts.is_empty() {
      "{}".to_string()
    } else {
      format!(
        "{{{}}}",
        record
          .timeouts
          .iter()
          .map(|(reason, count)| format!("{reason}={count}"))
          .collect::<Vec<_>>()
          .join(" ")
      )
    };

    format!(
      "group={group} windows={windows} overlay={overlay} dropped={dropped}\n\
       \x20 prep cmd_to_worker={cmd_to_worker}ms register={register:.1}ms \
       cover={cover}ms cover_ack={cover_ack}ms release_latency={release_latency}ms \
       settle=[{settle}]\n\
       \x20 startup sync_wait={sync_wait}ms tween_start={tween_start}ms first_move={first_move}ms\n\
       \x20 run ticks={ticks} interval(min={i_min:.1} p50={i_p50:.1} p95={i_p95:.1} p99={i_p99:.1} max={i_max:.1}) \
       flush(p50={f_p50:.1} p95={f_p95:.1} max={f_max:.1}) \
       tick(p50={t_p50:.2} p95={t_p95:.2} max={t_max:.2}) \
       flush_failures={flush_failures} missed_refresh~{missed:.0}\n\
       \x20 cleanup finish={finish}ms removed={removed}ms retargets={retargets} \
       cancelled={cancelled} aborted={aborted} timeouts={timeouts}\n\
       \x20 restack count={restacks} time={restack_time:.1}ms reregistered={reregistrations} \
       total={total:.1}ms",
      group = record.group,
      windows = record.windows,
      overlay = match record.overlay_created {
        Some(true) => "created",
        Some(false) => "reused",
        None => "unknown",
      },
      dropped = self.dropped_before,
      cmd_to_worker = delta(record.received_at, record.command_at),
      register = millis(record.registration_time),
      cover = elapsed(record.cover_drawn_at),
      cover_ack = elapsed(record.cover_acked_at),
      release_latency = delta(record.released_at, record.cover_acked_at),
      settle = settle,
      sync_wait = delta(record.tween_started_at, record.received_at),
      tween_start = elapsed(record.tween_started_at),
      first_move = elapsed(record.first_move_at),
      ticks = record.ticks,
      flush_failures = record.flush_failures,
      finish = elapsed(record.tween_finished_at),
      removed = elapsed(record.removed_at),
      retargets = record.retargets,
      cancelled = record.cancellations,
      aborted = record.aborts,
      restacks = record.restacks,
      restack_time = millis(record.restack_time),
      reregistrations = record.reregistrations,
    )
  }
}

/// Queue of summaries for the writer thread.
struct SummarySink {
  tx: SyncSender<GroupSummary>,
  dropped: Arc<AtomicU64>,
}

impl SummarySink {
  /// Starts the writer thread, which owns the log file.
  fn spawn(path: PathBuf) -> anyhow::Result<Self> {
    let (tx, rx) = mpsc::sync_channel(SUMMARY_QUEUE);

    thread::Builder::new()
      .name("animation-diagnostics".to_string())
      .spawn(move || write_summaries(&path, &rx))?;

    Ok(Self {
      tx,
      dropped: Arc::new(AtomicU64::new(0)),
    })
  }

  /// Queues a summary, without ever blocking the worker. Summaries are
  /// dropped (and counted) if the writer can't keep up.
  fn send(&self, mut summary: GroupSummary) {
    summary.dropped_before = self.dropped.swap(0, Ordering::Relaxed);

    match self.tx.try_send(summary) {
      Ok(()) | Err(TrySendError::Disconnected(_)) => {}
      Err(TrySendError::Full(_)) => {
        self.dropped.fetch_add(1, Ordering::Relaxed);
      }
    }
  }
}

/// Writes queued summaries until the sink is dropped, rotating the log
/// once it exceeds [`MAX_LOG_BYTES`].
fn write_summaries(path: &Path, rx: &Receiver<GroupSummary>) {
  let mut file = open_log(path);
  let mut written = file
    .as_ref()
    .and_then(|file| file.get_ref().metadata().ok())
    .map_or(0, |metadata| metadata.len());

  for summary in rx {
    let line = summary.format();

    if written + line.len() as u64 >= MAX_LOG_BYTES {
      let _ = fs::remove_file(old_log_path(path));
      let _ = fs::rename(path, old_log_path(path));
      file = open_log(path);
      written = 0;
    }

    if let Some(writer) = file.as_mut() {
      if writeln!(writer, "{line}").is_ok() {
        written += line.len() as u64 + 1;
        let _ = writer.flush();
      }
    }
  }
}

/// Opens the log for appending, returning `None` if it can't be opened.
fn open_log(path: &Path) -> Option<BufWriter<File>> {
  if let Some(parent) = path.parent() {
    let _ = fs::create_dir_all(parent);
  }

  match OpenOptions::new().create(true).append(true).open(path) {
    Ok(file) => Some(BufWriter::new(file)),
    Err(err) => {
      tracing::warn!("Failed to open animation diagnostics log: {err}");
      None
    }
  }
}

/// Path of the rotated log.
fn old_log_path(path: &Path) -> PathBuf {
  let mut old = path.to_path_buf();
  old.set_extension("log.old");
  old
}

/// Collects the timing of animation groups, if enabled.
///
/// Every method is cheap when diagnostics are disabled, and the enabled
/// path only appends numbers to pre-reserved buffers. Summaries are
/// formatted and written by the [`SummarySink`]'s thread.
pub struct Diagnostics {
  sink: Option<SummarySink>,
  groups: HashMap<u64, GroupRecord>,

  /// Groups with at least one animation in flight. Frame-wide samples
  /// are recorded for each of them.
  active: Vec<u64>,

  /// When the last frame was fully drawn, to measure frame intervals.
  last_frame_end: Option<Instant>,

  /// Processing time of the last tick, excluding the wait for the
  /// compositor.
  last_tick: Duration,

  /// Compositor wait failures as of the last frame.
  last_flush_failures: u64,

  /// Refresh period reported by the backend, if any.
  refresh: Option<Duration>,
}

impl Diagnostics {
  /// Creates diagnostics that are enabled according to the environment.
  ///
  /// Disabled unless `GLIDEWM_ANIMATION_DIAGNOSTICS` is set to a value
  /// other than `0`. Summaries are written to
  /// `~/.glidewm/animation.log`, or to the path in
  /// `GLIDEWM_ANIMATION_DIAGNOSTICS_FILE`.
  #[cfg(not(test))]
  pub fn from_env() -> Self {
    let is_enabled = std::env::var(ENABLE_VAR).is_ok_and(|value| {
      value != "0" && !value.eq_ignore_ascii_case("false")
    });

    if !is_enabled {
      return Self::disabled();
    }

    let path =
      std::env::var_os(FILE_VAR).map(PathBuf::from).or_else(|| {
        Some(home::home_dir()?.join(".glidewm").join("animation.log"))
      });

    let Some(path) = path else {
      tracing::warn!(
        "Animation diagnostics are enabled, but no log path is available."
      );
      return Self::disabled();
    };

    match SummarySink::spawn(path) {
      Ok(sink) => Self::with_sink(Some(sink)),
      Err(err) => {
        tracing::warn!("Failed to start animation diagnostics: {err}");
        Self::disabled()
      }
    }
  }

  /// Creates diagnostics that are always disabled, for tests and
  /// platforms without animations.
  #[cfg(test)]
  pub fn from_env() -> Self {
    Self::disabled()
  }

  /// Creates diagnostics that write to the given log path.
  #[cfg(test)]
  pub fn writing_to(path: PathBuf) -> anyhow::Result<Self> {
    Ok(Self::with_sink(Some(SummarySink::spawn(path)?)))
  }

  /// Creates diagnostics that queue summaries on the given channel,
  /// without a writer thread.
  #[cfg(test)]
  pub fn collecting(tx: SyncSender<GroupSummary>) -> Self {
    Self::with_sink(Some(SummarySink {
      tx,
      dropped: Arc::new(AtomicU64::new(0)),
    }))
  }

  /// Creates disabled diagnostics.
  pub fn disabled() -> Self {
    Self::with_sink(None)
  }

  /// Creates diagnostics that report through `sink`, if any.
  fn with_sink(sink: Option<SummarySink>) -> Self {
    Self {
      sink,
      groups: HashMap::new(),
      active: Vec::new(),
      last_frame_end: None,
      last_tick: Duration::ZERO,
      last_flush_failures: 0,
      refresh: None,
    }
  }

  /// Whether summaries are collected.
  #[cfg(test)]
  pub fn is_enabled(&self) -> bool {
    self.sink.is_some()
  }

  /// Records an animation that was begun for `group`.
  ///
  /// `requested_at` is when the main thread created the request.
  pub fn begin(
    &mut self,
    group: u64,
    requested_at: Option<Instant>,
    now: Instant,
  ) {
    if self.sink.is_none() {
      return;
    }

    let record = self
      .groups
      .entry(group)
      .or_insert_with(|| GroupRecord::new(group, now));

    let was_idle = record.in_flight == 0;

    record.in_flight += 1;
    record.windows += 1;

    if let Some(at) = requested_at {
      record.command_at =
        Some(record.command_at.map_or(at, |previous| previous.min(at)));
    }

    if was_idle {
      // Don't count the idle time before the group as a frame interval.
      self.last_frame_end = None;
      self.active.push(group);
    }
  }

  /// Records a thumbnail registration and whether it created the
  /// backend's resources.
  pub fn thumbnail_registered(
    &mut self,
    group: u64,
    elapsed: Duration,
    created: bool,
  ) {
    let Some(record) = self.groups.get_mut(&group) else {
      return;
    };

    record.registrations += 1;
    record.registration_time += elapsed;
    record.overlay_created.get_or_insert(created);
  }

  /// Records when a covering thumbnail was drawn.
  pub fn cover_drawn(&mut self, group: u64, now: Instant) {
    if let Some(record) = self.groups.get_mut(&group) {
      record.cover_drawn_at.get_or_insert(now);
    }
  }

  /// Records when the covering thumbnail was reported.
  pub fn covered(&mut self, group: u64, now: Instant) {
    if let Some(record) = self.groups.get_mut(&group) {
      record.cover_acked_at.get_or_insert(now);
    }
  }

  /// Records when the main thread released a covered animation.
  pub fn released(&mut self, group: u64, now: Instant) {
    if let Some(record) = self.groups.get_mut(&group) {
      record.released_at.get_or_insert(now);
    }
  }

  /// Records how long a hidden window took to settle.
  pub fn settled(
    &mut self,
    group: u64,
    elapsed: Duration,
    timed_out: bool,
  ) {
    let Some(record) = self.groups.get_mut(&group) else {
      return;
    };

    if timed_out {
      record.add_timeout("settle");
    }

    if record.settle_samples.len() < MAX_SETTLE_SAMPLES {
      record
        .settle_samples
        .push(SettleSample { elapsed, timed_out });
    }
  }

  /// Records when the group's tween started.
  pub fn tween_started(&mut self, group: u64, now: Instant) {
    if let Some(record) = self.groups.get_mut(&group) {
      record.tween_started_at.get_or_insert(now);
    }
  }

  /// Records the first drawn frame that moved.
  pub fn moved(&mut self, group: u64, now: Instant) {
    if let Some(record) = self.groups.get_mut(&group) {
      record.first_move_at.get_or_insert(now);
    }
  }

  /// Records when a tween reached its end.
  pub fn tween_finished(&mut self, group: u64, now: Instant) {
    if let Some(record) = self.groups.get_mut(&group) {
      record.tween_finished_at.get_or_insert(now);
    }
  }

  /// Records that an animation was redirected.
  pub fn retargeted(&mut self, group: u64) {
    if let Some(record) = self.groups.get_mut(&group) {
      record.retargets += 1;
    }
  }

  /// Records a timeout with the given reason.
  pub fn timeout(&mut self, group: u64, reason: &'static str) {
    if let Some(record) = self.groups.get_mut(&group) {
      record.add_timeout(reason);
    }
  }

  /// Records that an animation of `group` ended.
  pub fn ended(&mut self, group: u64, now: Instant, reason: EndReason) {
    let Some(record) = self.groups.get_mut(&group) else {
      return;
    };

    record.in_flight = record.in_flight.saturating_sub(1);

    match reason {
      EndReason::Finished => {}
      EndReason::Cancelled => record.cancellations += 1,
      EndReason::Replaced => {
        record.cancellations += 1;
        record.add_timeout("replaced");
      }
      EndReason::Aborted(reason) => {
        record.aborts += 1;
        record.add_timeout(reason);
      }
    }

    if record.in_flight == 0 {
      self.finish(group, now);
    }
  }

  /// Records a restack pass of the thumbnails.
  pub fn restacked(&mut self, elapsed: Duration, reregistered: u32) {
    for group in &self.active {
      if let Some(record) = self.groups.get_mut(group) {
        record.restacks += 1;
        record.restack_time += elapsed;
        record.reregistrations += reregistered;
      }
    }
  }

  /// Records the processing time of a tick, excluding the compositor
  /// wait.
  pub fn tick_finished(&mut self, elapsed: Duration) {
    self.last_tick = elapsed;
  }

  /// Records a completed frame.
  ///
  /// `now` is when waiting for the compositor returned, `flush` is how
  /// long that wait took.
  pub fn frame(
    &mut self,
    now: Instant,
    flush: Duration,
    backend: &BackendDiagnostics,
  ) {
    if self.sink.is_none() {
      return;
    }

    if let Some(refresh) = backend.refresh_period {
      self.refresh = Some(refresh);
    }

    let new_failures = backend
      .flush_failures
      .saturating_sub(self.last_flush_failures);
    self.last_flush_failures = backend.flush_failures;

    let interval = self
      .last_frame_end
      .map(|last| now.saturating_duration_since(last));

    self.last_frame_end = Some(now);

    let tick = self.last_tick;

    for group in &self.active {
      if let Some(record) = self.groups.get_mut(group) {
        record.flush_failures += new_failures;

        if let Some(interval) = interval {
          record.record_frame(interval, flush, tick);
        }
      }
    }
  }

  /// Hands the record of a group whose animations are all gone to the
  /// sink.
  fn finish(&mut self, group: u64, now: Instant) {
    let Some(mut record) = self.groups.remove(&group) else {
      return;
    };

    self.active.retain(|active| *active != group);

    if self.active.is_empty() {
      self.last_frame_end = None;
    }

    record.removed_at.get_or_insert(now);

    // Without a refresh period from the backend, the fastest frames of
    // the group are the best available estimate.
    let refresh = self.refresh.or_else(|| {
      let mut intervals = record.intervals.clone();
      if intervals.is_empty() {
        return None;
      }
      intervals.sort_by(|a, b| {
        a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
      });
      Some(Duration::from_secs_f64(
        intervals[intervals.len() / 10] / 1000.0,
      ))
    });

    if let Some(sink) = &self.sink {
      sink.send(GroupSummary {
        record,
        dropped_before: 0,
        refresh,
      });
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Creates collecting diagnostics and the receiver of its summaries.
  fn collecting() -> (Diagnostics, Receiver<GroupSummary>) {
    let (tx, rx) = mpsc::sync_channel(SUMMARY_QUEUE);
    (Diagnostics::collecting(tx), rx)
  }

  fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
  }

  #[test]
  fn disabled_diagnostics_record_nothing() {
    let mut diagnostics = Diagnostics::disabled();
    let now = Instant::now();

    diagnostics.begin(1, Some(now), now);
    diagnostics.thumbnail_registered(1, ms(2), true);
    diagnostics.frame(now, ms(16), &BackendDiagnostics::default());
    diagnostics.ended(1, now, EndReason::Finished);

    assert!(!diagnostics.is_enabled());
    assert_eq!(diagnostics.groups.len(), 0);
    assert_eq!(diagnostics.active.len(), 0);
  }

  #[test]
  fn summarizes_a_finished_group() {
    let (mut diagnostics, rx) = collecting();
    let t0 = Instant::now();
    let backend = BackendDiagnostics {
      refresh_period: Some(ms(16)),
      ..Default::default()
    };

    diagnostics.begin(7, Some(t0.checked_sub(ms(2)).unwrap()), t0);
    diagnostics.begin(7, Some(t0.checked_sub(ms(1)).unwrap()), t0);
    diagnostics.thumbnail_registered(7, ms(2), true);
    diagnostics.cover_drawn(7, t0 + ms(10));
    diagnostics.covered(7, t0 + ms(20));
    diagnostics.released(7, t0 + ms(22));
    diagnostics.settled(7, ms(5), false);
    diagnostics.settled(7, ms(300), true);
    diagnostics.tween_started(7, t0 + ms(30));
    diagnostics.moved(7, t0 + ms(40));
    diagnostics.tick_finished(ms(1));
    diagnostics.frame(t0 + ms(46), ms(16), &backend);
    diagnostics.frame(t0 + ms(63), ms(16), &backend);
    diagnostics.frame(t0 + ms(96), ms(16), &backend);
    diagnostics.restacked(ms(2), 3);
    diagnostics.retargeted(7);
    diagnostics.tween_finished(7, t0 + ms(520));

    // One animation of the group is still in flight: no summary yet.
    diagnostics.ended(7, t0 + ms(530), EndReason::Finished);
    assert!(rx.try_recv().is_err());

    diagnostics.ended(7, t0 + ms(540), EndReason::Finished);

    let summary = rx.try_recv().expect("summary of the finished group");
    let record = &summary.record;

    assert_eq!(record.windows, 2);
    // The first frame has no previous frame to measure against.
    assert_eq!(record.ticks, 2);
    assert_eq!(record.intervals, vec![17.0, 33.0]);
    assert_eq!(record.restacks, 1);
    assert_eq!(record.reregistrations, 3);
    assert_eq!(record.retargets, 1);
    assert_eq!(record.overlay_created, Some(true));
    assert_eq!(record.timeouts.get("settle"), Some(&1));

    // 17 ms fits one refresh; 33 ms misses one.
    assert_eq!(summary.refresh, Some(ms(16)));

    let text = summary.format();
    assert!(text.contains("group=7 windows=2 overlay=created"));
    assert!(text.contains("release_latency=2.0ms"));
    assert!(text.contains("settle=[5.0,300.0!]"));
    assert!(text.contains("missed_refresh~1"));
    assert!(text.contains("restack count=1"));
    assert!(text.contains("timeouts={settle=1}"));
  }

  #[test]
  fn counts_summaries_dropped_by_a_full_queue() {
    let (tx, rx) = mpsc::sync_channel(1);
    let mut diagnostics = Diagnostics::collecting(tx);
    let t0 = Instant::now();

    let mut finish = |group: u64| {
      diagnostics.begin(group, None, t0);
      diagnostics.ended(group, t0, EndReason::Finished);
    };

    finish(1);
    finish(2);

    // The queue holds one summary; the second was dropped.
    assert_eq!(rx.try_recv().unwrap().dropped_before, 0);
    assert!(rx.try_recv().is_err());

    // The next successful summary reports the drop.
    finish(3);
    assert_eq!(rx.try_recv().unwrap().dropped_before, 1);
  }

  #[test]
  fn writes_summaries_to_the_log() {
    let path = std::env::temp_dir().join(format!(
      "glidewm-animation-diag-{}.log",
      uuid::Uuid::new_v4()
    ));

    let mut diagnostics = Diagnostics::writing_to(path.clone()).unwrap();
    let t0 = Instant::now();

    diagnostics.begin(42, None, t0);
    diagnostics.tween_started(42, t0 + ms(16));
    diagnostics.tick_finished(ms(1));
    diagnostics.frame(t0 + ms(33), ms(16), &BackendDiagnostics::default());
    diagnostics.frame(t0 + ms(50), ms(16), &BackendDiagnostics::default());
    diagnostics.ended(42, t0 + ms(500), EndReason::Finished);

    // The writer thread drains the queue after the sink is dropped.
    drop(diagnostics);

    let deadline = Instant::now() + Duration::from_secs(5);
    let text = loop {
      let text = std::fs::read_to_string(&path).unwrap_or_default();

      if text.contains("group=42") || Instant::now() > deadline {
        break text;
      }

      std::thread::sleep(ms(20));
    };

    let _ = std::fs::remove_file(&path);

    assert!(text.contains("group=42"), "log was: {text}");
    assert!(text.contains("startup"));
    assert!(text.contains("run ticks="));
  }
}
