//! Scenario C2: snapshot cache behavior.
//!
//! A deterministic simulation of a workspace switch sequence on a fake
//! clock, using the pure cache from [`crate::cache`]. Nothing here touches
//! the GPU or a real window: a switch consumes a cached incoming snapshot
//! and fills the cache with a departure capture of the outgoing workspace,
//! exactly like the planned C2 path.
//!
//! The sequence covers cold starts, warm returns, returns after a long
//! absence, invalidation storms, lock/session/suspend events, layout
//! revalidation, the 4K working pair that cannot fit the budget, and
//! cancellation at every capture phase. One [`SwitchRow`] is emitted per
//! switch; aggregate statistics are reported next to the unfiltered
//! sequence.

use std::{
  collections::{BTreeMap, BTreeSet},
  time::Duration,
};

use serde_json::{json, Value};

use super::Options;
use crate::{
  cache::{
    CacheConfig, CacheError, CacheKey, CaptureOutcome, CapturePhase,
    FakeClock, GpuHandle, InvalidationEvent, Lookup, MonitorRect,
    OutputId, Payload, PixelSize, SessionId, SnapshotCache,
    SnapshotLayout, WorkspaceId,
  },
  metrics::Stats,
  report::{Backend, Environment, Outcome, SwitchRow},
};

/// Duration of one slide.
const SLIDE: Duration = Duration::from_millis(500);

/// Time spent in each capture phase (pending, acquired, copying).
const CAPTURE_STEP: Duration = Duration::from_millis(10);

/// Time to grab the incoming image on the live path.
const LIVE_GRAB: Duration = Duration::from_millis(12);

/// Windows involved in every simulated switch.
const WINDOW_COUNT: u32 = 8;

/// Workspace A of the simulation.
const WORKSPACE_A: u64 = 0xa;

/// Workspace B of the simulation.
const WORKSPACE_B: u64 = 0xb;

/// Workspace C of the simulation.
const WORKSPACE_C: u64 = 0xc;

/// Runs the cache scenario.
///
/// Returns the JSON payload consumed by
/// [`crate::report::Report::from_payload`].
///
/// # Errors
///
/// Returns an error when the cache cannot be created or a switch violates
/// the capture lifecycle.
pub fn run(
  _options: &Options,
  _environment: &Environment,
) -> anyhow::Result<Value> {
  let mut simulation = Simulation::new()?;
  simulation.run_sequence()?;
  simulation.into_payload()
}

/// What happens to the departure capture of one switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureAction {
  /// Run the capture to completion.
  Complete,
  /// Cancel the capture at the given phase.
  CancelAt(CapturePhase),
  /// Invalidate with the event mid-capture, then deliver the late reply.
  InvalidateMidCapture(InvalidationEvent),
}

impl CaptureAction {
  /// Whether this action cancels at `phase`.
  fn cancels_at(self, phase: CapturePhase) -> bool {
    matches!(self, Self::CancelAt(at) if at == phase)
  }
}

/// Result of the departure capture of one switch.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CaptureReport {
  /// Time the capture occupied before it was released.
  elapsed: Duration,
  /// Whether a payload was inserted.
  inserted: bool,
  /// Why the capture did not produce a usable image, if it did not.
  fallback: Option<String>,
  /// Phase the capture was cancelled at, if any.
  cancelled_at: Option<CapturePhase>,
}

/// One row of the compact sequence log.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SequenceStep {
  switch_id: u64,
  from: WorkspaceId,
  to: WorkspaceId,
  actual: Backend,
  fallback: Option<String>,
}

/// Deterministic C2 simulation.
struct Simulation {
  cache: SnapshotCache,
  clock: FakeClock,
  session: SessionId,
  output: OutputId,
  layout: SnapshotLayout,
  next_switch: u64,
  next_handle: u64,
  rows: Vec<SwitchRow>,
  sequence: Vec<SequenceStep>,
  seen: BTreeSet<WorkspaceId>,
  last_visit: BTreeMap<WorkspaceId, Duration>,
  warm_hits: u64,
  cold_inits: u64,
  misses: u64,
  returns_after_absence: u64,
  fallbacks: BTreeMap<String, u64>,
  cancellation_phases: BTreeSet<CapturePhase>,
}

impl Simulation {
  /// Creates an empty simulation on the default 1920x1200 layout.
  ///
  /// # Errors
  ///
  /// Returns an error when the cache configuration is invalid.
  fn new() -> anyhow::Result<Self> {
    let cache = SnapshotCache::new(CacheConfig::default())?;
    let layout = SnapshotLayout::new(PixelSize::new(1920, 1200), 96)
      .with_work_area(MonitorRect::new(0, 0, 1920, 1160));
    let workspace_a = workspace(WORKSPACE_A);
    let mut seen = BTreeSet::new();
    seen.insert(workspace_a);
    let mut last_visit = BTreeMap::new();
    last_visit.insert(workspace_a, Duration::ZERO);

    Ok(Self {
      cache,
      clock: FakeClock::new(),
      session: SessionId::new(1),
      output: OutputId::new(1),
      layout,
      next_switch: 1,
      next_handle: 0,
      rows: Vec::new(),
      sequence: Vec::new(),
      seen,
      last_visit,
      warm_hits: 0,
      cold_inits: 0,
      misses: 0,
      returns_after_absence: 0,
      fallbacks: BTreeMap::new(),
      cancellation_phases: BTreeSet::new(),
    })
  }

  /// Current key of `workspace`.
  const fn key(&self, workspace: WorkspaceId) -> CacheKey {
    self.cache.key(self.session, self.output, workspace)
  }

  /// A fresh opaque payload matching the current layout.
  fn payload(&mut self) -> Payload {
    self.next_handle = self.next_handle.saturating_add(1);
    Payload::new(GpuHandle::new(self.next_handle), self.layout.bytes())
  }

  /// Records a fallback reason.
  fn record_fallback(&mut self, reason: &str) {
    let count = self.fallbacks.entry(reason.to_string()).or_insert(0);
    *count = count.saturating_add(1);
  }

  /// Runs the whole deterministic sequence.
  ///
  /// # Errors
  ///
  /// Propagates capture lifecycle violations.
  fn run_sequence(&mut self) -> anyhow::Result<()> {
    let (a, b, c) = (
      workspace(WORKSPACE_A),
      workspace(WORKSPACE_B),
      workspace(WORKSPACE_C),
    );

    // 1-2: a cold start, then the first warm return.
    self.switch(a, b, Duration::ZERO, CaptureAction::Complete)?;
    self.switch(b, a, Duration::from_secs(1), CaptureAction::Complete)?;

    // 3-5: a short cycle that fills all three entry slots.
    self.switch(
      a,
      b,
      Duration::from_millis(600),
      CaptureAction::Complete,
    )?;
    self.switch(
      b,
      c,
      Duration::from_millis(500),
      CaptureAction::Complete,
    )?;
    self.switch(
      c,
      a,
      Duration::from_millis(300),
      CaptureAction::Complete,
    )?;

    // 6-7: a return after a long absence (expired), then a quick warm hit.
    self.switch(a, b, Duration::from_secs(5), CaptureAction::Complete)?;
    self.switch(
      b,
      a,
      Duration::from_millis(300),
      CaptureAction::Complete,
    )?;

    // 8-10: an invalidation storm; every late capture is rejected.
    self.switch(
      a,
      c,
      Duration::from_millis(100),
      CaptureAction::InvalidateMidCapture(
        InvalidationEvent::WindowResized { workspace: a },
      ),
    )?;
    self.switch(
      c,
      a,
      Duration::from_millis(100),
      CaptureAction::InvalidateMidCapture(
        InvalidationEvent::MonitorChanged {
          output: self.output,
        },
      ),
    )?;
    self.switch(
      a,
      b,
      Duration::from_millis(100),
      CaptureAction::InvalidateMidCapture(
        InvalidationEvent::BackgroundChanged,
      ),
    )?;

    // 11: a locked desktop blocks capture until it is unlocked.
    self.cache.invalidate(InvalidationEvent::Locked);
    self.switch(
      b,
      a,
      Duration::from_millis(100),
      CaptureAction::Complete,
    )?;
    self.cache.resume();

    // 12-13: a logon-session switch starts a new identity.
    self.session = SessionId::new(2);
    self.cache.invalidate(InvalidationEvent::SessionSwitched {
      session: self.session,
    });
    self.switch(
      a,
      b,
      Duration::from_millis(100),
      CaptureAction::Complete,
    )?;
    self.switch(
      b,
      a,
      Duration::from_millis(500),
      CaptureAction::Complete,
    )?;

    // 14-15: suspend blocks capture until the machine resumed.
    self.cache.invalidate(InvalidationEvent::Suspended);
    self.switch(
      a,
      b,
      Duration::from_millis(100),
      CaptureAction::Complete,
    )?;
    self.cache.resume();
    self.switch(
      b,
      a,
      Duration::from_millis(200),
      CaptureAction::Complete,
    )?;

    // 16-17: a DPI change without an event still rejects by revalidation.
    self.layout = self.layout.with_dpi(120);
    self.switch(
      a,
      b,
      Duration::from_millis(100),
      CaptureAction::Complete,
    )?;
    self.switch(
      b,
      a,
      Duration::from_millis(100),
      CaptureAction::Complete,
    )?;

    // 18-20: a 4K working pair exceeds the 32 MiB budget.
    self.layout = SnapshotLayout::new(PixelSize::new(3840, 2160), 120);
    self.cache.invalidate(InvalidationEvent::MonitorChanged {
      output: self.output,
    });
    self.switch(
      a,
      b,
      Duration::from_millis(100),
      CaptureAction::Complete,
    )?;
    self.switch(
      b,
      a,
      Duration::from_millis(100),
      CaptureAction::Complete,
    )?;
    self.switch(
      a,
      c,
      Duration::from_millis(100),
      CaptureAction::Complete,
    )?;

    // 21-28: cancellation at every capture phase.
    self.layout = SnapshotLayout::new(PixelSize::new(1920, 1200), 96)
      .with_work_area(MonitorRect::new(0, 0, 1920, 1160));
    self.cache.invalidate(InvalidationEvent::MonitorChanged {
      output: self.output,
    });
    for phase in [
      CapturePhase::Pending,
      CapturePhase::Acquired,
      CapturePhase::Copying,
      CapturePhase::Inserted,
    ] {
      // Warm the incoming workspace, then cancel the departure capture.
      self.switch(
        b,
        a,
        Duration::from_millis(100),
        CaptureAction::Complete,
      )?;
      self.switch(
        c,
        a,
        Duration::from_millis(100),
        CaptureAction::CancelAt(phase),
      )?;
    }

    // 29-30: device loss blocks, shutdown closes for good.
    self.cache.invalidate(InvalidationEvent::DeviceLost);
    self.switch(a, b, Duration::ZERO, CaptureAction::Complete)?;
    self.cache.resume();
    self.cache.invalidate(InvalidationEvent::Shutdown);
    self.switch(b, a, Duration::ZERO, CaptureAction::Complete)?;

    Ok(())
  }

  /// Runs one switch from `from` to `to`.
  ///
  /// The incoming workspace is looked up; the outgoing workspace is
  /// captured according to `action`. A cached incoming image is only
  /// used for the animation when the outgoing capture also produced a
  /// usable image, because C2 animates two snapshots.
  ///
  /// # Errors
  ///
  /// Propagates capture lifecycle violations.
  fn switch(
    &mut self,
    from: WorkspaceId,
    to: WorkspaceId,
    gap: Duration,
    action: CaptureAction,
  ) -> anyhow::Result<()> {
    self.clock.advance(gap);
    let visited_at = self.clock.elapsed();

    let mut row =
      SwitchRow::new(self.next_switch, Backend::Cache, WINDOW_COUNT);
    self.next_switch = self.next_switch.saturating_add(1);

    let first_visit = !self.seen.contains(&to);
    if let Some(last) = self.last_visit.get(&to).copied() {
      if visited_at.saturating_sub(last) > self.cache.config().max_age {
        self.returns_after_absence =
          self.returns_after_absence.saturating_add(1);
      }
    }

    let incoming_key = self.key(to);
    let mut pinned = false;
    match self.cache.lookup(&incoming_key, &self.layout, &self.clock) {
      Lookup::Hit(hit) => {
        self.warm_hits = self.warm_hits.saturating_add(1);
        pinned = self.cache.pin(&incoming_key);
        row.cache_age_ms = Some(ms(hit.age));
      }
      Lookup::Miss(miss) => {
        if first_visit {
          self.cold_inits = self.cold_inits.saturating_add(1);
        } else {
          self.misses = self.misses.saturating_add(1);
        }
        row.actual_backend = Backend::A;
        row.fallback_reason = Some(miss.reason.to_string());
      }
    }

    let capture = self.run_capture(from, action)?;
    if !capture.elapsed.is_zero() {
      row.capture_ms = Some(ms(capture.elapsed));
    }
    if capture.inserted {
      row.gpu_copy_ms = Some(2.5);
    }

    if row.actual_backend == Backend::Cache && !capture.inserted {
      row.actual_backend = Backend::A;
      row.fallback_reason = capture
        .fallback
        .clone()
        .or_else(|| Some("outgoing_unavailable".to_string()));
    } else if row.actual_backend == Backend::A {
      // A capture that actually ran and then failed (stale reply,
      // cancellation) is the dominant story; a refused start only
      // overrides the lookup reason while the desktop is blocked.
      let overrides = !capture.elapsed.is_zero()
        || self.cache.is_blocked()
        || self.cache.is_closed();
      if overrides {
        if let Some(reason) = &capture.fallback {
          row.fallback_reason = Some(reason.clone());
        }
      }
    }

    let first_submit_ms = if row.actual_backend == Backend::Cache {
      0.25
    } else {
      ms(LIVE_GRAB)
    };
    row.first_submit_ms = Some(first_submit_ms);
    row.first_visible_motion_ms = Some(first_submit_ms + 16.7);
    row.release_ms = Some(first_submit_ms + 0.5);
    row.motion_end_ms = Some(first_submit_ms + ms(SLIDE));
    row.last_settle_ms = row.motion_end_ms;
    row.native_visible_ms = Some(first_submit_ms + ms(SLIDE) + 1.0);
    row.overlay_removed_ms = Some(first_submit_ms + ms(SLIDE) + 2.0);
    row.max_gap_ms = Some(16.7);
    row.duplicate_frames = Some(0);
    row.cover_ack_ms = Some(match row.actual_backend {
      Backend::Cache => 0.5,
      _ => row.capture_ms.unwrap_or(ms(LIVE_GRAB)),
    });
    row.peak_bytes = Some(self.cache.total_bytes());
    row.outcome = Some(if row.actual_backend == Backend::Cache {
      Outcome::Completed
    } else if capture.cancelled_at.is_some() {
      Outcome::Cancelled
    } else {
      Outcome::Fallback
    });

    if let Some(reason) = &row.fallback_reason {
      self.record_fallback(reason);
    }
    self.sequence.push(SequenceStep {
      switch_id: row.switch_id,
      from,
      to,
      actual: row.actual_backend,
      fallback: row.fallback_reason.clone(),
    });
    self.rows.push(row);

    if pinned {
      let _ = self.cache.unpin(&incoming_key);
    }
    self.clock.advance(SLIDE);
    self.seen.insert(to);
    self.last_visit.insert(to, visited_at);

    Ok(())
  }

  /// Runs the departure capture of `from`.
  ///
  /// # Errors
  ///
  /// Propagates capture lifecycle violations.
  fn run_capture(
    &mut self,
    from: WorkspaceId,
    action: CaptureAction,
  ) -> anyhow::Result<CaptureReport> {
    let key = self.key(from);
    let ticket = match self.cache.begin_capture(
      key,
      self.layout,
      self.layout.bytes(),
      &self.clock,
    ) {
      Ok(ticket) => ticket,
      Err(err) => {
        return Ok(CaptureReport {
          elapsed: Duration::ZERO,
          inserted: false,
          fallback: Some(capture_error_reason(&err).to_string()),
          cancelled_at: None,
        });
      }
    };

    let mut elapsed = Duration::ZERO;

    // Pending.
    if action.cancels_at(CapturePhase::Pending) {
      let _ = self.cache.cancel_capture(&ticket);
      return Ok(self.cancelled_report(CapturePhase::Pending, elapsed));
    }
    self.clock.advance(CAPTURE_STEP);
    elapsed += CAPTURE_STEP;

    // Acquired.
    self.cache.mark_acquired(&ticket)?;
    if action.cancels_at(CapturePhase::Acquired) {
      let _ = self.cache.cancel_capture(&ticket);
      return Ok(self.cancelled_report(CapturePhase::Acquired, elapsed));
    }
    self.clock.advance(CAPTURE_STEP);
    elapsed += CAPTURE_STEP;

    // Copying.
    self.cache.mark_copying(&ticket)?;
    if action.cancels_at(CapturePhase::Copying) {
      let _ = self.cache.cancel_capture(&ticket);
      return Ok(self.cancelled_report(CapturePhase::Copying, elapsed));
    }
    self.clock.advance(CAPTURE_STEP);
    elapsed += CAPTURE_STEP;

    // Insertion (or invalidation just before the late reply).
    if let CaptureAction::InvalidateMidCapture(event) = action {
      self.cache.invalidate(event);
    }
    let payload = self.payload();
    let outcome = self.cache.finish_capture(&ticket, payload, &self.clock);
    let inserted = matches!(outcome, CaptureOutcome::Inserted { .. });
    let fallback = match &outcome {
      CaptureOutcome::Inserted { .. } => None,
      CaptureOutcome::RejectedStale { .. } => {
        Some("late_capture_rejected".to_string())
      }
      CaptureOutcome::RejectedBudget { .. } => {
        Some("capture_budget_rejected".to_string())
      }
      CaptureOutcome::WrongPhase { .. } => {
        Some("capture_wrong_phase".to_string())
      }
      CaptureOutcome::DuplicateRelease { .. } => {
        Some("capture_duplicate_release".to_string())
      }
      CaptureOutcome::Cancelled { .. } => {
        Some("capture_cancelled".to_string())
      }
      CaptureOutcome::UnknownTicket { .. } => {
        Some("capture_unknown_ticket".to_string())
      }
    };

    let mut cancelled_at = None;
    if action.cancels_at(CapturePhase::Inserted) {
      let duplicate = self.cache.cancel_capture(&ticket);
      if matches!(duplicate, CaptureOutcome::DuplicateRelease { .. }) {
        self.cancellation_phases.insert(CapturePhase::Inserted);
        cancelled_at = Some(CapturePhase::Inserted);
      }
    }

    Ok(CaptureReport {
      elapsed,
      inserted,
      fallback,
      cancelled_at,
    })
  }

  /// Report of a capture cancelled at `phase`.
  fn cancelled_report(
    &mut self,
    phase: CapturePhase,
    elapsed: Duration,
  ) -> CaptureReport {
    self.cancellation_phases.insert(phase);
    CaptureReport {
      elapsed,
      inserted: false,
      fallback: Some(format!("capture_cancelled_{phase}")),
      cancelled_at: Some(phase),
    }
  }

  /// Builds the scenario payload with aggregate statistics.
  ///
  /// # Errors
  ///
  /// Returns an error when the switch rows cannot be serialized.
  fn into_payload(self) -> anyhow::Result<Value> {
    let stats = self.cache.stats();
    let hit_ages: Vec<f64> =
      stats.hit_ages.iter().map(|age| ms(*age)).collect();
    let grabs: Vec<f64> = stats
      .grab_latencies
      .iter()
      .map(|latency| ms(*latency))
      .collect();
    let misses_by_reason: BTreeMap<String, u64> = stats
      .misses_by_reason
      .iter()
      .map(|(reason, count)| (reason.to_string(), *count))
      .collect();
    let cancellations_by_phase: BTreeMap<String, u64> = stats
      .cancellations_by_phase
      .iter()
      .map(|(phase, count)| (phase.to_string(), *count))
      .collect();
    let cancellation_phases: Vec<String> = self
      .cancellation_phases
      .iter()
      .map(ToString::to_string)
      .collect();
    let sequence: Vec<Value> = self
      .sequence
      .iter()
      .map(|step| {
        json!({
          "switch_id": step.switch_id,
          "from": step.from.to_string(),
          "to": step.to.to_string(),
          "actual_backend": step.actual,
          "fallback_reason": step.fallback,
        })
      })
      .collect();

    Ok(json!({
      "status": "ok",
      "switches": serde_json::to_value(&self.rows)?,
      "aggregate": {
        "eligible_switches": self.rows.len(),
        "warm_hits": self.warm_hits,
        "cold_init": self.cold_inits,
        "misses": self.misses,
        "returns_after_absence": self.returns_after_absence,
        "hit_rate": stats.hit_rate(),
        "fallbacks": self.fallbacks,
        "cancellation_phases": cancellation_phases,
        "cache": {
          "hits": stats.hits,
          "misses": stats.misses,
          "misses_by_reason": misses_by_reason,
          "hit_age_ms": Stats::from_samples(&hit_ages),
          "evictions": stats.evictions,
          "evicted_bytes": stats.evicted_bytes,
          "invalidated_entries": stats.invalidated_entries,
          "captures_started": stats.captures_started,
          "captures_inserted": stats.captures_inserted,
          "cancellations": stats.cancellations,
          "cancellations_by_phase": cancellations_by_phase,
          "stale_rejections": stats.stale_rejections,
          "budget_rejections": stats.budget_rejections,
          "wrong_phase_rejections": stats.wrong_phase_rejections,
          "duplicate_releases": stats.duplicate_releases,
          "first_grab_ms": Stats::from_samples(&grabs),
          "peak_retained_bytes": stats.peak_retained_bytes,
          "peak_transient_bytes": stats.peak_transient_bytes,
          "peak_total_bytes": stats.peak_total_bytes,
          "retained_bytes": self.cache.retained_bytes(),
          "transient_bytes": self.cache.transient_bytes(),
          "in_flight_captures": self.cache.in_flight_captures(),
        },
        "config": {
          "max_age_ms": ms(self.cache.config().max_age),
          "max_entries": self.cache.config().max_entries,
          "max_bytes": self.cache.config().max_bytes,
        },
      },
      "unfiltered_sequence": sequence,
    }))
  }
}

/// The workspace with the given numeric tag.
fn workspace(tag: u64) -> WorkspaceId {
  WorkspaceId::from_u128(u128::from(tag))
}

/// Maps a capture setup error to a fallback reason.
fn capture_error_reason(error: &CacheError) -> &'static str {
  match error {
    CacheError::Blocked => "capture_blocked",
    CacheError::Closed => "capture_closed",
    CacheError::BudgetExhausted { .. } => "working_pair_exceeds_budget",
    CacheError::StaleGeneration { .. } => "stale_generation",
    CacheError::AlreadyInFlight(_) => "capture_already_in_flight",
    CacheError::InvalidConfig(_) => "invalid_config",
    CacheError::UnknownTicket(_) => "unknown_ticket",
    CacheError::InvalidPhase { .. } => "invalid_capture_phase",
  }
}

/// Milliseconds of a duration, rounded to microseconds.
fn ms(duration: Duration) -> f64 {
  let value = duration.as_secs_f64() * 1000.0;
  (value * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Runs the scenario and returns its payload.
  fn payload() -> Value {
    run(&Options::default(), &Environment::default()).unwrap()
  }

  #[test]
  fn scenario_is_deterministic() {
    assert_eq!(payload(), payload());
  }

  #[test]
  fn every_row_parses_as_a_switch_row() {
    let payload = payload();
    let switches = payload["switches"].clone();
    let rows: Vec<SwitchRow> = serde_json::from_value(switches).unwrap();

    assert_eq!(rows.len(), 30);
    for (index, row) in rows.iter().enumerate() {
      assert_eq!(row.switch_id, index as u64 + 1);
      assert_eq!(row.requested_backend, Backend::Cache);
      assert!(row.outcome.is_some());
    }
  }

  #[test]
  fn aggregate_reports_hits_cold_starts_and_misses_separately() {
    let payload = payload();
    let aggregate = &payload["aggregate"];

    for field in ["warm_hits", "cold_init", "misses"] {
      let count = aggregate[field].as_u64().unwrap();
      assert!(count > 0, "{field} must be exercised, got {count}");
    }
    assert!(aggregate["returns_after_absence"].as_u64().unwrap() > 0);
    assert!(aggregate["hit_rate"].as_f64().unwrap() > 0.0);
  }

  #[test]
  fn invalidation_storm_rejects_late_captures() {
    let payload = payload();
    let cache = &payload["aggregate"]["cache"];

    // Three storm switches plus the lock, session, suspend, device-loss
    // and shutdown invalidations.
    assert!(cache["stale_rejections"].as_u64().unwrap() >= 3);
    assert!(
      payload["aggregate"]["fallbacks"]["late_capture_rejected"]
        .as_u64()
        .unwrap()
        >= 3
    );
  }

  #[test]
  fn four_k_pair_falls_back() {
    let payload = payload();
    let fallbacks = &payload["aggregate"]["fallbacks"];

    assert!(
      fallbacks["working_pair_exceeds_budget"].as_u64().unwrap() >= 1,
      "4K pair must fall back: {fallbacks}"
    );
    assert!(
      payload["aggregate"]["cache"]["budget_rejections"]
        .as_u64()
        .unwrap()
        >= 1
    );
  }

  #[test]
  fn cancellation_is_exercised_at_every_phase() {
    let payload = payload();
    let phases = payload["aggregate"]["cancellation_phases"]
      .as_array()
      .unwrap();

    for phase in ["pending", "acquired", "copying", "inserted"] {
      assert!(
        phases.iter().any(|value| value == phase),
        "missing cancellation phase {phase}: {phases:?}"
      );
    }
  }

  #[test]
  fn payload_carries_no_pixels_or_titles() {
    let text = payload().to_string();
    assert!(!text.contains("title"));
    assert!(!text.contains("payload"));
    // Workspace identities are hex strings, never names.
    assert!(text.contains(&workspace(WORKSPACE_A).to_string()));
  }
}
