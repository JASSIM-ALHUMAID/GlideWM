//! Scenario A: measure the existing live-thumbnail path.
//!
//! The run emulates the production worker's live-thumbnail workspace
//! switch on the foreign fixture windows:
//!
//! - One monitor-sized, click-through, non-activating popup mirrors the
//!   production thumbnail overlay. Every fixture is registered on it as a
//!   live DWM thumbnail, drawn 1:1 at opacity 255.
//! - A switch posts `WM_FIXTURE_MOVE` to every fixture and polls
//!   `GetWindowRect` per composition tick exactly like the worker's
//!   `Settling` phase. The slow fixture defers its move by `--slow-ms`
//!   while its message loop stays responsive. A group barrier holds the
//!   animation back until every member settled or reached the settle
//!   timeout.
//! - Once the barrier opens, the slide is animated in the thumbnail layer
//!   with GlideWM's reference curve and the same per-edge rounding as
//!   `timeline::Frame::lerp`, paced by `DwmFlush` and measured with QPC.
//!
//! Two arms run on the same fixtures, alternating in balanced blocks:
//!
//! - **A** mirrors `worker.rs`: the readiness pass runs before the settle
//!   pass, so a group whose last member settles during a tick starts on
//!   the next tick.
//! - **A1** runs the settle pass first and then a readiness pass that
//!   starts the whole group with one shared timestamp. The group is never
//!   split: a slow participant is carried along, never dropped.

use std::{
  cmp::Ordering,
  mem::size_of,
  sync::atomic::{AtomicBool, Ordering as AtomicOrdering},
  time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use windows::{
  core::{w, PCWSTR},
  Win32::{
    Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::{
      Dwm::{
        DwmFlush, DwmRegisterThumbnail, DwmUnregisterThumbnail,
        DwmUpdateThumbnailProperties, DWM_THUMBNAIL_PROPERTIES,
        DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE,
        DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
      },
      Gdi::{
        BeginPaint, EndPaint, GetMonitorInfoW, MonitorFromWindow,
        MONITORINFO, MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT,
      },
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW,
      GetWindowRect, RegisterClassW, SendMessageTimeoutW, ShowWindow,
      GWL_EXSTYLE, HTTRANSPARENT, SMTO_ABORTIFHUNG, SW_SHOWNOACTIVATE,
      WM_ERASEBKGND, WM_GETTEXT, WM_NCHITTEST, WM_PAINT, WNDCLASSW,
      WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
      WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    },
  },
};

use super::Options;
use crate::{
  compose, fixtures,
  geometry::SlideDirection,
  metrics::{Qpc, QpcTick, Stats},
  report::{Backend, Environment, Outcome, RectInfo, SwitchRow},
};

/// Slide margin beyond the monitor edge, mirroring
/// `packages/wm/src/animation/geometry.rs`.
const SLIDE_MARGIN_PX: i32 = 64;

/// GlideWM's reference easing curve, `[0.22, 1.0, 0.36, 1.0]`.
const GLIDE_CURVE: CubicBezier = CubicBezier::new(0.22, 1.0, 0.36, 1.0);

/// Settle timeout, mirroring `worker.rs`'s `SETTLE_TIMEOUT`.
///
/// A window that did not reach its target and did not stay stable for long
/// enough is carried into the group anyway once this elapsed. The timeout
/// is a failure reason, never evidence of readiness.
const SETTLE_TIMEOUT_MS: f64 = 250.0;

/// Maximum distance of one edge from the target that still counts as
/// positioned, mirroring `worker.rs`'s `SETTLE_TOLERANCE_PX`.
const SETTLE_TOLERANCE_PX: i32 = 2;

/// Consecutive unchanged frames that count as settled when a window does
/// not match its target exactly, mirroring `worker.rs`'s
/// `SETTLE_STABLE_FRAMES`.
const SETTLE_STABLE_FRAMES: u32 = 3;

/// Fallback pacing when the compositor cannot be waited on, mirroring the
/// DWM backend of `worker.rs`.
const FALLBACK_FRAME: Duration = Duration::from_millis(16);

/// Upper bound of switches in one run, so a bad command line cannot
/// allocate an unbounded schedule.
const MAX_SWITCHES: usize = 10_000;

/// Title prefix of fixture windows (`wa2-fixture-ws<ws>-i<index>[-slow]`).
const FIXTURE_TITLE_PREFIX: &str = "wa2-fixture-ws";

/// Window class of the thumbnail-destination popup.
const THUMBNAIL_OVERLAY_CLASS: PCWSTR =
  w!("GlideWMProbeV2ThumbnailOverlay");

/// Whether the thumbnail popup class was registered in this process.
static THUMBNAIL_OVERLAY_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Runs scenario A.
///
/// Returns the JSON payload consumed by
/// [`crate::report::Report::from_payload`]: the switch rows, the scene, the
/// per-arm aggregates and the per-switch details.
///
/// # Errors
///
/// Returns an error when the fixtures cannot be discovered, the overlay or
/// its thumbnails cannot be created, a window handle becomes invalid, or a
/// thumbnail update fails. The overlay guard releases every registered
/// thumbnail on all of these paths.
pub fn run(
  options: &Options,
  _environment: &Environment,
) -> Result<Value> {
  let qpc = Qpc::new().context("initialize the QPC clock")?;
  let discovered = discover_fixtures(options)?;
  let first = discovered
    .first()
    .ok_or_else(|| anyhow!("no fixture windows were discovered"))?;
  let monitor = monitor_metrics(first.window)?;

  let mut workspace_ids: Vec<u32> =
    discovered.iter().map(|found| found.workspace_id).collect();
  workspace_ids.sort_unstable();
  workspace_ids.dedup();
  if workspace_ids.len() != 2 {
    bail!(
      "expected fixtures on exactly two workspaces, found {workspace_ids:?}"
    );
  }

  let distance = slide_distance(monitor.bounds);
  let mut overlay = ThumbnailOverlay::create(monitor.bounds)
    .context("create the thumbnail overlay")?;
  let overlay_ex_style = overlay.ex_style();

  let mut fixtures = Vec::with_capacity(discovered.len());
  for found in discovered {
    let workspace = workspace_ids
      .iter()
      .position(|id| *id == found.workspace_id)
      .ok_or_else(|| {
        anyhow!(
          "workspace {} is missing from the workspace list",
          found.workspace_id
        )
      })?;
    let source_size = rect_size(found.rect);
    let clip = monitor_clip(found.rect, monitor.work_area, monitor.bounds);

    let thumbnail = overlay.register(found.window).with_context(|| {
      format!("register the thumbnail of {}", found.title)
    })?;
    let drawn = draw_thumbnail(
      &overlay,
      thumbnail,
      found.rect,
      source_size,
      clip,
    )
    .with_context(|| format!("draw the thumbnail of {}", found.title))?;

    fixtures.push(Fixture {
      window: found.window,
      title: found.title,
      workspace,
      workspace_id: found.workspace_id,
      index: found.index,
      is_slow: found.is_slow,
      base: found.rect,
      clip,
      thumbnail,
      drawn,
      from: found.rect,
      to: found.rect,
    });
  }

  let total = total_switches(options)?;
  let schedule = ArmSchedule::balanced(total);

  let mut context = RunContext {
    qpc,
    overlay,
    fixtures,
    monitor,
    distance,
    duration_ms: options.duration.as_secs_f64() * 1000.0,
    slow_ms: options.slow.as_secs_f64() * 1000.0,
    displayed: 0,
  };

  let warmups = usize::try_from(options.warmups).unwrap_or(usize::MAX);
  let mut rows: Vec<SwitchRow> = Vec::new();
  let mut details: Vec<SwitchDetails> = Vec::new();
  let mut totals = [ArmTotals::default(), ArmTotals::default()];
  let mut status = "ok";
  let mut failure: Option<String> = None;

  for (sequence, &arm) in schedule.arms.iter().enumerate() {
    let is_warmup = sequence < warmups;
    let record = context.run_switch(sequence, arm)?;

    let should_stop = match &record.end {
      SwitchEnd::Completed => false,
      SwitchEnd::Cancelled => {
        status = "cancelled";
        true
      }
      SwitchEnd::Failed(reason) => {
        status = "failed";
        failure = Some(reason.clone());
        true
      }
    };

    if !is_warmup {
      totals[arm.index()].record(&record);
      rows.push(record.row);
      details.push(record.details);
    }

    if should_stop {
      break;
    }
  }

  let scene = SceneSummary {
    monitor: RectInfo::from(context.monitor.bounds),
    work_area: RectInfo::from(context.monitor.work_area),
    slide_distance_px: context.distance,
    curve: [
      GLIDE_CURVE.x1,
      GLIDE_CURVE.y1,
      GLIDE_CURVE.x2,
      GLIDE_CURVE.y2,
    ],
    duration_ms: context.duration_ms,
    settle_timeout_ms: SETTLE_TIMEOUT_MS,
    settle_tolerance_px: SETTLE_TOLERANCE_PX,
    settle_stable_frames: SETTLE_STABLE_FRAMES,
    windows: context.fixtures.len(),
    workspaces: workspace_ids,
    slow_window: context
      .fixtures
      .iter()
      .find(|fixture| fixture.is_slow)
      .map(|fixture| fixture.title.clone()),
    overlay_ex_style,
    warmups: options.warmups,
    switches: options.switches,
  };

  let aggregate = json!({
    "a": totals[0].summary(),
    "a1": totals[1].summary(),
  });

  let mut payload = json!({
    "status": status,
    "switches": rows,
    "scene": scene,
    "aggregate": aggregate,
    "switch_details": details,
  });

  if let Some(reason) = failure {
    payload["failure"] = json!(reason);
  }

  Ok(payload)
}

/// Scheduling arm of a switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm {
  /// Production ordering: readiness pass before the settle pass.
  A,

  /// Two-pass ordering: settle first, then one shared readiness pass.
  A1,
}

impl Arm {
  /// Short name used in reports.
  const fn as_str(self) -> &'static str {
    match self {
      Self::A => "a",
      Self::A1 => "a1",
    }
  }

  /// Order of the settle and start passes inside one tick.
  const fn tick_order(self) -> TickOrder {
    match self {
      Self::A => TickOrder::StartThenSettle,
      Self::A1 => TickOrder::SettleThenStart,
    }
  }

  /// The other arm.
  const fn other(self) -> Self {
    match self {
      Self::A => Self::A1,
      Self::A1 => Self::A,
    }
  }

  /// Position of the arm's totals, `0` for A and `1` for A1.
  const fn index(self) -> usize {
    match self {
      Self::A => 0,
      Self::A1 => 1,
    }
  }
}

/// Balanced sequence of A and A1 switches.
///
/// The arms alternate in blocks of two, and every second block swaps the
/// order inside the pair. With an even number of switches each arm runs
/// exactly half of them, and because the slide direction alternates per
/// switch, each arm sees both directions equally often.
struct ArmSchedule {
  /// One arm per switch.
  arms: Vec<Arm>,
}

impl ArmSchedule {
  /// Builds a balanced schedule of `total` switches.
  fn balanced(total: usize) -> Self {
    let arms = (0..total)
      .map(|index| {
        let first = if (index / 2) % 2 == 0 {
          Arm::A
        } else {
          Arm::A1
        };

        if index % 2 == 0 {
          first
        } else {
          first.other()
        }
      })
      .collect();

    Self { arms }
  }
}

/// Order of the settle and start passes inside one tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TickOrder {
  /// Readiness first, then settle (arm A, mirrors `worker.rs`).
  StartThenSettle,

  /// Settle first, then readiness (arm A1).
  SettleThenStart,
}

/// A cubic Bézier easing curve, mirroring
/// `packages/wm/src/animation/bezier.rs`.
///
/// The curve runs from `(0, 0)` to `(1, 1)` with control points
/// `(x1, y1)` and `(x2, y2)`; `x` is the linear progress and `y` the eased
/// value.
#[derive(Clone, Copy, Debug)]
struct CubicBezier {
  x1: f64,
  y1: f64,
  x2: f64,
  y2: f64,
}

impl CubicBezier {
  /// Creates a curve from its control points.
  const fn new(x1: f64, y1: f64, x2: f64, y2: f64) -> Self {
    Self { x1, y1, x2, y2 }
  }

  /// Eased value at `progress`, clamped to the endpoints.
  fn ease(&self, progress: f64) -> f64 {
    if progress <= 0.0 {
      return 0.0;
    }

    if progress >= 1.0 {
      return 1.0;
    }

    self.sample_y(self.solve_t(progress))
  }

  /// Finds the curve parameter `t` where `x(t) == progress`.
  ///
  /// Uses Newton-Raphson with a bisection fallback, exactly like the
  /// production implementation.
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

  /// Samples `x` at parameter `t`.
  fn sample_x(&self, t: f64) -> f64 {
    cubic_bezier(0.0, self.x1, self.x2, 1.0, t)
  }

  /// Samples `y` at parameter `t`.
  fn sample_y(&self, t: f64) -> f64 {
    cubic_bezier(0.0, self.y1, self.y2, 1.0, t)
  }

  /// Samples the derivative of `x` at parameter `t`.
  fn sample_dx(&self, t: f64) -> f64 {
    cubic_bezier_derivative(0.0, self.x1, self.x2, 1.0, t)
  }
}

/// Iterations of the Newton-Raphson root find.
const NEWTON_ITERATIONS: u32 = 8;

/// Iterations of the bisection fallback.
const BISECTION_ITERATIONS: u32 = 32;

/// Precision of the root find.
const SOLVE_EPSILON: f64 = 1e-7;

/// Evaluates a cubic Bézier at parameter `t`.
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

/// Slide distance of one workspace: the monitor width plus a margin.
fn slide_distance(bounds: RECT) -> i32 {
  bounds
    .right
    .saturating_sub(bounds.left)
    .saturating_add(SLIDE_MARGIN_PX)
}

/// Offset of a workspace strip from the monitor origin at a steady state.
///
/// The displayed workspace sits at the monitor origin, the workspace after
/// it one slide distance to the right and the one before it one slide
/// distance to the left.
fn steady_offset(
  workspace: usize,
  displayed: usize,
  distance: i32,
) -> i32 {
  match workspace.cmp(&displayed) {
    Ordering::Equal => 0,
    Ordering::Greater => distance,
    Ordering::Less => -distance,
  }
}

/// Translates `rect` horizontally by `dx`.
fn translated(rect: RECT, dx: i32) -> RECT {
  RECT {
    left: rect.left.saturating_add(dx),
    top: rect.top,
    right: rect.right.saturating_add(dx),
    bottom: rect.bottom,
  }
}

/// Size of a rectangle as `(width, height)`.
fn rect_size(rect: RECT) -> (i32, i32) {
  (rect.right - rect.left, rect.bottom - rect.top)
}

/// Interpolates two rectangles exactly like `timeline::Frame::lerp`.
///
/// Every edge is interpolated separately and rounded half away from zero,
/// so the probe's positions match the production animation pixel for
/// pixel.
fn lerp_rect(from: RECT, to: RECT, progress: f64) -> RECT {
  let lerp = |start: i32, end: i32| {
    let value =
      f64::from(start) + (f64::from(end) - f64::from(start)) * progress;

    // The interpolated values are between two screen coordinates, so the
    // cast cannot truncate.
    #[allow(clippy::cast_possible_truncation)]
    let rounded = value.round() as i32;

    rounded
  };

  RECT {
    left: lerp(from.left, to.left),
    top: lerp(from.top, to.top),
    right: lerp(from.right, to.right),
    bottom: lerp(from.bottom, to.bottom),
  }
}

/// Intersection of two rectangles, or `None` when they do not overlap
/// (touching edges do not overlap).
fn intersection(a: RECT, b: RECT) -> Option<RECT> {
  let rect = RECT {
    left: a.left.max(b.left),
    top: a.top.max(b.top),
    right: a.right.min(b.right),
    bottom: a.bottom.min(b.bottom),
  };

  (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

/// Smallest rectangle containing both rectangles.
fn union(a: RECT, b: RECT) -> RECT {
  RECT {
    left: a.left.min(b.left),
    top: a.top.min(b.top),
    right: a.right.max(b.right),
    bottom: a.bottom.max(b.bottom),
  }
}

/// Rect that sliding windows are clipped to, mirroring
/// `planner::monitor_clip`.
///
/// Windows are clipped to the monitor's working area so that they pass
/// underneath the taskbar and app bars like real windows would. A window
/// whose own rect covers more of the monitor (e.g. a fullscreen window) is
/// clipped to its rect instead.
fn monitor_clip(target: RECT, work_area: RECT, bounds: RECT) -> RECT {
  intersection(union(work_area, target), bounds).unwrap_or(bounds)
}

/// Visible destination and matching source of a 1:1 thumbnail drawn at
/// `destination` and clipped to `clip`.
///
/// Mirrors `animation::geometry::clip_thumbnail`: the source window is
/// stretched to fill the destination, so the cropped source is
/// proportional to the part of the destination outside the clip. Returns
/// `None` when nothing of the thumbnail is visible.
fn clip_thumbnail(
  destination: RECT,
  source_size: (i32, i32),
  clip: RECT,
) -> Option<(RECT, RECT)> {
  let (source_width, source_height) = source_size;

  if destination.right <= destination.left
    || destination.bottom <= destination.top
    || source_width <= 0
    || source_height <= 0
  {
    return None;
  }

  let full_source = RECT {
    left: 0,
    top: 0,
    right: source_width,
    bottom: source_height,
  };

  let visible = intersection(destination, clip)?;

  if visible == destination {
    return Some((visible, full_source));
  }

  let scale_x = f64::from(source_width)
    / f64::from(destination.right - destination.left);
  let scale_y = f64::from(source_height)
    / f64::from(destination.bottom - destination.top);

  let source = RECT {
    left: scale_offset(visible.left - destination.left, scale_x),
    top: scale_offset(visible.top - destination.top, scale_y),
    right: scale_offset(visible.right - destination.left, scale_x),
    bottom: scale_offset(visible.bottom - destination.top, scale_y),
  };

  (source.right > source.left && source.bottom > source.top)
    .then_some((visible, source))
}

/// Maps a destination offset to the source with `scale`.
#[allow(clippy::cast_possible_truncation)]
fn scale_offset(offset: i32, scale: f64) -> i32 {
  (f64::from(offset) * scale).round() as i32
}

/// Terminal state of one member of a group barrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemberOutcome {
  /// The window reached its target or stayed stable.
  Settled,

  /// The settle timeout elapsed first. This is a failure reason, not
  /// readiness.
  TimedOut,
}

impl MemberOutcome {
  /// Short name used in reports.
  const fn as_str(self) -> &'static str {
    match self {
      Self::Settled => "settled",
      Self::TimedOut => "timeout",
    }
  }
}

/// Why a member stopped waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettleReason {
  /// The window rect matches the target within the tolerance.
  AtTarget,

  /// The window rect stayed unchanged for the required frames.
  Stable,

  /// The settle timeout elapsed.
  TimedOut,
}

impl SettleReason {
  /// Barrier outcome of the reason.
  const fn outcome(self) -> MemberOutcome {
    match self {
      Self::AtTarget | Self::Stable => MemberOutcome::Settled,
      Self::TimedOut => MemberOutcome::TimedOut,
    }
  }

  /// Short name used in reports.
  const fn as_str(self) -> &'static str {
    match self {
      Self::AtTarget => "at_target",
      Self::Stable => "stable",
      Self::TimedOut => "timeout",
    }
  }
}

/// Why a group started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartReason {
  /// Every member settled before the timeout.
  Ready,

  /// At least one member did not settle in time.
  SettleTimeout,
}

impl StartReason {
  /// Short name used in reports.
  const fn as_str(self) -> &'static str {
    match self {
      Self::Ready => "ready",
      Self::SettleTimeout => "settle_timeout",
    }
  }
}

/// Start of one animated group.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GroupStart {
  /// Tick at which the group started.
  tick: u32,

  /// Time of the start, in milliseconds since the command.
  at_ms: f64,

  /// Why the group started.
  reason: StartReason,
}

/// One member of the group barrier.
#[derive(Clone, Copy, Debug, Default)]
struct BarrierMember {
  /// Terminal outcome, once known.
  outcome: Option<MemberOutcome>,

  /// Why the member stopped waiting.
  reason: Option<SettleReason>,

  /// Time of the terminal state, in milliseconds since the command.
  at_ms: Option<f64>,
}

/// Group barrier of one switch.
///
/// The barrier starts once, when every member is terminal, and never
/// again. A timeout makes the group terminal but is reported as its own
/// start reason.
#[derive(Clone, Debug)]
struct GroupBarrier {
  /// One entry per animated window.
  members: Vec<BarrierMember>,

  /// Start of the group, once it happened.
  started: Option<GroupStart>,
}

impl GroupBarrier {
  /// Creates a barrier for `count` members.
  fn new(count: usize) -> Self {
    Self {
      members: vec![BarrierMember::default(); count],
      started: None,
    }
  }

  /// Whether the member stopped waiting.
  fn is_terminal(&self, index: usize) -> bool {
    self
      .members
      .get(index)
      .is_some_and(|member| member.outcome.is_some())
  }

  /// Marks a member terminal. The first terminal state wins, so a repeated
  /// observation can never overwrite it.
  fn mark_terminal(
    &mut self,
    index: usize,
    reason: SettleReason,
    at_ms: f64,
  ) {
    if let Some(member) = self.members.get_mut(index) {
      if member.outcome.is_none() {
        member.outcome = Some(reason.outcome());
        member.reason = Some(reason);
        member.at_ms = Some(at_ms);
      }
    }
  }

  /// Whether every member stopped waiting.
  fn all_terminal(&self) -> bool {
    self.members.iter().all(|member| member.outcome.is_some())
  }

  /// Number of members that timed out.
  fn timeout_count(&self) -> usize {
    self
      .members
      .iter()
      .filter(|member| member.outcome == Some(MemberOutcome::TimedOut))
      .count()
  }

  /// Starts the group if every member is terminal, exactly once.
  ///
  /// Returns the start when it happened in this call and `None` when the
  /// group is not ready or already started.
  fn try_start(&mut self, tick: u32, at_ms: f64) -> Option<GroupStart> {
    if self.started.is_some() || !self.all_terminal() {
      return None;
    }

    let reason = if self.timeout_count() > 0 {
      StartReason::SettleTimeout
    } else {
      StartReason::Ready
    };

    let start = GroupStart {
      tick,
      at_ms,
      reason,
    };
    self.started = Some(start);

    Some(start)
  }

  /// Member that became terminal last, with its time.
  ///
  /// Ties go to the member with the higher index, so the result is
  /// deterministic.
  fn last_dependency(&self) -> Option<(usize, f64)> {
    self
      .members
      .iter()
      .enumerate()
      .filter_map(|(index, member)| member.at_ms.map(|at| (index, at)))
      .max_by(|(a_index, a), (b_index, b)| {
        a.total_cmp(b).then(a_index.cmp(b_index))
      })
  }
}

/// Settle state of one hidden window, mirroring the `Settling` phase of
/// `worker.rs`.
///
/// A window counts as settled when it reaches its target (within the
/// tolerance), when it stays unchanged for [`SETTLE_STABLE_FRAMES`] frames
/// after leaving its initial frame, or as timed out after
/// [`SETTLE_TIMEOUT_MS`]. A window that has not moved from its initial
/// frame never settles by stability, no matter how long it stays there.
#[derive(Clone, Debug)]
struct SettleTracker {
  /// Where the window should end up.
  target: RECT,

  /// Frame of the window before the move was requested.
  initial: RECT,

  /// Frame seen on the previous observation.
  last: Option<RECT>,

  /// Consecutive unchanged frames since the window left `initial`.
  stable_frames: u32,

  /// Time of the command, in the run's relative clock.
  since_ms: f64,

  /// How long the window may take before it is carried along.
  timeout_ms: f64,

  /// Final reason, once known.
  reason: Option<SettleReason>,
}

impl SettleTracker {
  /// Creates a tracker for a window moved from `initial` to `target`.
  fn new(
    target: RECT,
    initial: RECT,
    since_ms: f64,
    timeout_ms: f64,
  ) -> Self {
    Self {
      target,
      initial,
      last: None,
      stable_frames: 0,
      since_ms,
      timeout_ms,
      reason: None,
    }
  }

  /// Observes the current window frame and returns the final reason once
  /// the window stopped waiting.
  fn observe(
    &mut self,
    current: RECT,
    now_ms: f64,
  ) -> Option<SettleReason> {
    if let Some(reason) = self.reason {
      return Some(reason);
    }

    let at_target = is_near(current, self.target, SETTLE_TOLERANCE_PX);
    let has_moved = current != self.initial;

    if has_moved && self.last == Some(current) {
      self.stable_frames = self.stable_frames.saturating_add(1);
    } else {
      self.stable_frames = 0;
    }

    self.last = Some(current);

    self.reason = if at_target {
      Some(SettleReason::AtTarget)
    } else if self.stable_frames >= SETTLE_STABLE_FRAMES {
      Some(SettleReason::Stable)
    } else if now_ms - self.since_ms >= self.timeout_ms {
      Some(SettleReason::TimedOut)
    } else {
      None
    };

    self.reason
  }
}

/// Whether every edge of `rect` is within `tolerance` of `expected`.
fn is_near(rect: RECT, expected: RECT, tolerance: i32) -> bool {
  (rect.left - expected.left).abs() <= tolerance
    && (rect.top - expected.top).abs() <= tolerance
    && (rect.right - expected.right).abs() <= tolerance
    && (rect.bottom - expected.bottom).abs() <= tolerance
}

/// Simulates one group without Win32, used by the scheduling tests.
///
/// `settle_ticks[i]` is the tick at which member `i` reaches its target
/// (`None` when it never does) and `timeout_tick` the tick at which the
/// settle timeout elapses.
#[cfg(test)]
fn simulate_group(
  order: TickOrder,
  settle_ticks: &[Option<u32>],
  timeout_tick: u32,
  max_ticks: u32,
) -> Option<GroupStart> {
  let mut barrier = GroupBarrier::new(settle_ticks.len());

  for tick in 0..max_ticks {
    match order {
      TickOrder::StartThenSettle => {
        if let Some(start) = barrier.try_start(tick, f64::from(tick)) {
          return Some(start);
        }
        advance_members(&mut barrier, settle_ticks, timeout_tick, tick);
      }
      TickOrder::SettleThenStart => {
        advance_members(&mut barrier, settle_ticks, timeout_tick, tick);
        if let Some(start) = barrier.try_start(tick, f64::from(tick)) {
          return Some(start);
        }
      }
    }
  }

  None
}

/// Advances the members of a simulated group by one tick.
#[cfg(test)]
fn advance_members(
  barrier: &mut GroupBarrier,
  settle_ticks: &[Option<u32>],
  timeout_tick: u32,
  tick: u32,
) {
  for (index, settle) in settle_ticks.iter().enumerate() {
    if barrier.is_terminal(index) {
      continue;
    }

    if *settle == Some(tick) {
      barrier.mark_terminal(
        index,
        SettleReason::AtTarget,
        f64::from(tick),
      );
    } else if tick >= timeout_tick {
      barrier.mark_terminal(
        index,
        SettleReason::TimedOut,
        f64::from(tick),
      );
    }
  }
}

/// One fixture window with its thumbnail and slide state.
struct Fixture {
  /// Native window handle owned by the helper.
  window: HWND,

  /// Window title, which identifies the fixture in the report.
  title: String,

  /// Workspace position in the ordered workspace list (`0` or `1`).
  workspace: usize,

  /// Workspace ID painted by the fixture.
  workspace_id: u32,

  /// Index of the fixture inside its workspace.
  index: u32,

  /// Whether the fixture defers its moves.
  is_slow: bool,

  /// On-screen rectangle at the start of the run.
  base: RECT,

  /// Rect that thumbnails are clipped to.
  clip: RECT,

  /// DWM thumbnail ID.
  thumbnail: isize,

  /// Visible destination that was drawn last.
  drawn: Option<RECT>,

  /// Destination at the start of the current switch.
  from: RECT,

  /// Destination at the end of the current switch.
  to: RECT,
}

impl Fixture {
  /// Size of the source window.
  fn source_size(&self) -> (i32, i32) {
    rect_size(self.base)
  }
}

/// One drawn animation frame.
struct DrawnFrame {
  /// Time of the draw, in milliseconds since the command.
  at_ms: f64,

  /// Time spent submitting every thumbnail update.
  submit_ms: f64,

  /// Whether any visible destination changed since the previous draw.
  changed: bool,

  /// Whether this was the last frame of the tween.
  finished: bool,
}

/// Samples collected while one switch animates.
#[derive(Default)]
struct SwitchSamples {
  /// Submission cost of every drawn frame.
  submits_ms: Vec<f64>,

  /// Intervals between animated frame starts.
  intervals_ms: Vec<f64>,

  /// Frames that repeated the previous visible destinations.
  duplicate_frames: u32,

  /// Time of the first frame with a changed destination.
  first_motion_ms: Option<f64>,

  /// Tick of the first frame with a changed destination.
  first_motion_tick: Option<u32>,

  /// Time of the first submitted frame.
  first_submit_ms: Option<f64>,

  /// Time of the final tween frame.
  motion_end_ms: Option<f64>,

  /// Number of drawn frames.
  ticks: u32,

  /// Frames where `DwmFlush` failed.
  flush_failures: u32,
}

/// How a switch ended.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SwitchEnd {
  /// The animation ran to completion (possibly after a settle timeout).
  Completed,

  /// The emergency cancel key stopped the switch.
  Cancelled,

  /// A thumbnail operation failed.
  Failed(String),
}

/// Result of one switch.
struct SwitchRecord {
  /// Summary row of the report.
  row: SwitchRow,

  /// Extra per-switch payload fields.
  details: SwitchDetails,

  /// How the switch ended.
  end: SwitchEnd,

  /// Start of the group, if it started.
  started: Option<GroupStart>,

  /// Submission cost of every drawn frame.
  submits_ms: Vec<f64>,

  /// Intervals between animated frame starts.
  intervals_ms: Vec<f64>,

  /// Settle time of every member that stopped waiting.
  settle_ms: Vec<f64>,

  /// Members that timed out.
  timeout_count: usize,

  /// Thumbnail updates that failed.
  abort_count: usize,

  /// Frames that repeated the previous visible destinations.
  duplicate_frames: u32,

  /// Frames where `DwmFlush` failed.
  flush_failures: u32,
}

/// Per-switch payload fields beyond the [`SwitchRow`] summary.
#[derive(Serialize)]
struct SwitchDetails {
  /// Monotonic switch identifier (shared with the row).
  switch_id: u64,

  /// Scheduling arm, `a` or `a1`.
  arm: &'static str,

  /// Slide direction, `forward` or `backward`.
  direction: &'static str,

  /// Configured delay of the slow fixture, in milliseconds.
  slow_ms: f64,

  /// Why the group started, or `null` when it never did.
  start_reason: Option<&'static str>,

  /// Command-to-group-start latency, in milliseconds.
  command_to_group_start_ms: Option<f64>,

  /// Ticks between the command and the group start.
  ticks_to_start: Option<u32>,

  /// Time of the first submitted frame, in milliseconds.
  first_submit_ms: Option<f64>,

  /// Tick of the first frame with a changed destination.
  first_motion_tick: Option<u32>,

  /// Number of drawn frames.
  ticks: u32,

  /// Submission cost per frame.
  submit_ms: Option<Stats>,

  /// Intervals between animated frames.
  frame_intervals_ms: Option<Stats>,

  /// Settle state of every fixture window.
  windows: Vec<WindowSettleDetail>,

  /// Member that became terminal last.
  last_dependency: Option<String>,

  /// Members that timed out.
  timeout_count: usize,

  /// Thumbnail updates that failed.
  abort_count: usize,

  /// Frames that repeated the previous visible destinations.
  duplicate_frames: u32,

  /// Frames where `DwmFlush` failed.
  flush_failures: u32,

  /// Thumbnails repositioned to the expected start pose before the
  /// command (only the first switch needs this).
  pose_resyncs: u32,

  /// Final state of the switch.
  outcome: &'static str,
}

/// Settle state of one fixture in a switch.
#[derive(Serialize)]
struct WindowSettleDetail {
  /// Window title.
  title: String,

  /// Workspace ID painted by the fixture.
  workspace: u32,

  /// Index inside the workspace.
  index: u32,

  /// Whether the fixture defers its moves.
  slow: bool,

  /// Time until the member stopped waiting, in milliseconds.
  settle_ms: Option<f64>,

  /// `settled` or `timeout`.
  outcome: Option<&'static str>,

  /// `at_target`, `stable` or `timeout`.
  reason: Option<&'static str>,
}

/// Aggregate of one arm over all measured switches.
#[derive(Serialize)]
struct ArmSummary {
  /// Measured switches.
  switches: usize,

  /// Command-to-group-start latency.
  start_latency_ms: Option<Stats>,

  /// Ticks between command and group start.
  ticks_to_start: Option<Stats>,

  /// Command-to-first-visible-motion latency.
  first_motion_ms: Option<Stats>,

  /// Submission cost per drawn frame.
  submit_ms: Option<Stats>,

  /// Intervals between animated frames.
  frame_intervals_ms: Option<Stats>,

  /// Settle time of every window.
  settle_ms: Option<Stats>,

  /// Members that timed out.
  timeouts: usize,

  /// Thumbnail updates that failed.
  aborts: usize,

  /// Frames that repeated the previous visible destinations.
  duplicate_frames: u32,

  /// Frames where `DwmFlush` failed.
  flush_failures: u32,

  /// Switches stopped by the emergency cancel key.
  cancelled: usize,
}

/// Raw samples of one arm.
#[derive(Default)]
struct ArmTotals {
  switches: usize,
  start_latency_ms: Vec<f64>,
  ticks_to_start: Vec<f64>,
  first_motion_ms: Vec<f64>,
  submits_ms: Vec<f64>,
  intervals_ms: Vec<f64>,
  settle_ms: Vec<f64>,
  timeouts: usize,
  aborts: usize,
  duplicate_frames: u32,
  flush_failures: u32,
  cancelled: usize,
}

impl ArmTotals {
  /// Adds one measured switch.
  fn record(&mut self, record: &SwitchRecord) {
    self.switches += 1;

    if let Some(start) = record.started {
      self.start_latency_ms.push(start.at_ms);
      self.ticks_to_start.push(f64::from(start.tick));
    }

    if let Some(first_motion) = record.row.first_visible_motion_ms {
      self.first_motion_ms.push(first_motion);
    }

    self.submits_ms.extend_from_slice(&record.submits_ms);
    self.intervals_ms.extend_from_slice(&record.intervals_ms);
    self.settle_ms.extend_from_slice(&record.settle_ms);
    self.timeouts += record.timeout_count;
    self.aborts += record.abort_count;
    self.duplicate_frames = self
      .duplicate_frames
      .saturating_add(record.duplicate_frames);
    self.flush_failures =
      self.flush_failures.saturating_add(record.flush_failures);

    if record.end == SwitchEnd::Cancelled {
      self.cancelled += 1;
    }
  }

  /// Summarizes the samples.
  fn summary(&self) -> ArmSummary {
    ArmSummary {
      switches: self.switches,
      start_latency_ms: Stats::from_samples(&self.start_latency_ms),
      ticks_to_start: Stats::from_samples(&self.ticks_to_start),
      first_motion_ms: Stats::from_samples(&self.first_motion_ms),
      submit_ms: Stats::from_samples(&self.submits_ms),
      frame_intervals_ms: Stats::from_samples(&self.intervals_ms),
      settle_ms: Stats::from_samples(&self.settle_ms),
      timeouts: self.timeouts,
      aborts: self.aborts,
      duplicate_frames: self.duplicate_frames,
      flush_failures: self.flush_failures,
      cancelled: self.cancelled,
    }
  }
}

/// Fixed description of the measured scene.
#[derive(Serialize)]
struct SceneSummary {
  /// Bounds of the monitor that owns the fixtures.
  monitor: RectInfo,

  /// Working area of that monitor.
  work_area: RectInfo,

  /// Slide distance, monitor width plus the margin.
  slide_distance_px: i32,

  /// Easing control points.
  curve: [f64; 4],

  /// Slide duration.
  duration_ms: f64,

  /// Settle timeout.
  settle_timeout_ms: f64,

  /// Settle tolerance.
  settle_tolerance_px: i32,

  /// Stable frames required for a settle.
  settle_stable_frames: u32,

  /// Number of fixture windows.
  windows: usize,

  /// Workspace IDs in slide order.
  workspaces: Vec<u32>,

  /// Title of the slow fixture, if any.
  slow_window: Option<String>,

  /// Extended window style of the thumbnail popup.
  overlay_ex_style: isize,

  /// Warm-up switches.
  warmups: u32,

  /// Measured switches.
  switches: u32,
}

/// State of one run.
struct RunContext {
  /// QPC clock.
  qpc: Qpc,

  /// Thumbnail destination popup.
  overlay: ThumbnailOverlay,

  /// Fixture windows.
  fixtures: Vec<Fixture>,

  /// Monitor bounds and work area.
  monitor: MonitorMetrics,

  /// Slide distance.
  distance: i32,

  /// Slide duration, in milliseconds.
  duration_ms: f64,

  /// Configured slow delay, in milliseconds.
  slow_ms: f64,

  /// Workspace that is currently displayed.
  displayed: usize,
}

impl RunContext {
  /// Runs one switch and records it.
  ///
  /// # Errors
  ///
  /// Returns an error when a fixture window cannot be read or moved; a
  /// failed thumbnail update is recorded in the switch instead.
  fn run_switch(
    &mut self,
    sequence: usize,
    arm: Arm,
  ) -> Result<SwitchRecord> {
    let direction = if self.displayed == 0 {
      SlideDirection::Forward
    } else {
      SlideDirection::Backward
    };
    let to_displayed = 1 - self.displayed;

    for fixture in &mut self.fixtures {
      let from_offset =
        steady_offset(fixture.workspace, self.displayed, self.distance);
      let to_offset =
        steady_offset(fixture.workspace, to_displayed, self.distance);
      fixture.from = translated(fixture.base, from_offset);
      fixture.to = translated(fixture.base, to_offset);
    }

    let pose_resyncs = self.ensure_from_pose()?;

    let initial = self
      .fixtures
      .iter()
      .map(|fixture| {
        window_rect(fixture.window)
          .with_context(|| format!("read rect of {}", fixture.title))
      })
      .collect::<Result<Vec<_>>>()?;

    let command_at = self.qpc.now();

    for fixture in &self.fixtures {
      fixtures::move_fixture(
        fixture.window,
        fixture.to.left,
        fixture.to.top,
      )
      .with_context(|| format!("move {}", fixture.title))?;
    }

    let mut trackers: Vec<SettleTracker> = self
      .fixtures
      .iter()
      .zip(&initial)
      .map(|(fixture, initial)| {
        SettleTracker::new(fixture.to, *initial, 0.0, SETTLE_TIMEOUT_MS)
      })
      .collect();

    let mut barrier = GroupBarrier::new(self.fixtures.len());
    let mut animation: Option<Animation> = None;
    let mut samples = SwitchSamples::default();
    let mut last_frame_start: Option<QpcTick> = None;
    let mut cancelled = false;
    let mut failure: Option<String> = None;
    let mut aborted = false;
    let mut tick: u32 = 0;

    loop {
      let tick_start = self.qpc.now();

      if compose::pump_messages() {
        cancelled = true;
        break;
      }

      if animation.is_some() {
        if let Some(last) = last_frame_start {
          samples
            .intervals_ms
            .push(self.qpc.ms_between(last, tick_start));
        }
      }

      let now_ms = self.qpc.ms_between(command_at, tick_start);

      match arm.tick_order() {
        TickOrder::StartThenSettle => {
          if animation.is_none()
            && barrier.try_start(tick, now_ms).is_some()
          {
            animation = Some(Animation::new(tick_start));
          }

          if let Err(err) = settle_pass(
            &self.fixtures,
            &mut trackers,
            &mut barrier,
            now_ms,
          ) {
            failure = Some(format!("{err:#}"));
            break;
          }
        }
        TickOrder::SettleThenStart => {
          if let Err(err) = settle_pass(
            &self.fixtures,
            &mut trackers,
            &mut barrier,
            now_ms,
          ) {
            failure = Some(format!("{err:#}"));
            break;
          }

          if animation.is_none()
            && barrier.try_start(tick, now_ms).is_some()
          {
            animation = Some(Animation::new(tick_start));
          }
        }
      }

      if let Some(started_at) =
        animation.as_ref().map(|anim| anim.started_at)
      {
        match self.draw_animated_frame(started_at, command_at) {
          Ok(drawn) => {
            samples.ticks = samples.ticks.saturating_add(1);
            samples.submits_ms.push(drawn.submit_ms);

            if samples.first_submit_ms.is_none() {
              samples.first_submit_ms = Some(drawn.at_ms);
            }

            if drawn.changed {
              if samples.first_motion_ms.is_none() {
                samples.first_motion_ms = Some(drawn.at_ms);
                samples.first_motion_tick = Some(tick);
              }
            } else {
              samples.duplicate_frames =
                samples.duplicate_frames.saturating_add(1);
            }

            if drawn.finished {
              samples.motion_end_ms = Some(drawn.at_ms);
              if let Some(animation) = &mut animation {
                animation.finished = true;
              }
            }

            last_frame_start = Some(tick_start);
          }
          Err(err) => {
            aborted = true;
            failure = Some(format!("{err:#}"));
            break;
          }
        }
      }

      // Pace at the composition refresh rate; fall back to sleeping when
      // the compositor cannot be waited on.
      // SAFETY: `DwmFlush` has no preconditions.
      match unsafe { DwmFlush() } {
        Ok(()) => {}
        Err(_) => {
          samples.flush_failures =
            samples.flush_failures.saturating_add(1);
          std::thread::sleep(FALLBACK_FRAME);
        }
      }

      if animation.as_ref().is_some_and(|anim| anim.finished) {
        break;
      }

      tick = tick.saturating_add(1);
    }

    self.displayed = to_displayed;

    let outcome = if cancelled {
      Outcome::Cancelled
    } else if failure.is_some() {
      Outcome::Failed
    } else {
      Outcome::Completed
    };

    let window_count =
      u32::try_from(self.fixtures.len()).unwrap_or(u32::MAX);
    let mut row = SwitchRow::new(
      u64::try_from(sequence).unwrap_or(u64::MAX) + 1,
      Backend::A,
      window_count,
    );
    row.last_settle_ms = barrier.last_dependency().map(|(_, at_ms)| at_ms);
    row.first_submit_ms = samples.first_submit_ms;
    row.first_visible_motion_ms = samples.first_motion_ms;
    row.motion_end_ms = samples.motion_end_ms;
    row.max_gap_ms =
      Stats::from_samples(&samples.intervals_ms).map(|stats| stats.max);
    row.duplicate_frames = Some(samples.duplicate_frames);
    row.outcome = Some(outcome);

    let windows = self
      .fixtures
      .iter()
      .enumerate()
      .map(|(index, fixture)| {
        let member =
          barrier.members.get(index).copied().unwrap_or_default();

        WindowSettleDetail {
          title: fixture.title.clone(),
          workspace: fixture.workspace_id,
          index: fixture.index,
          slow: fixture.is_slow,
          settle_ms: member.at_ms,
          outcome: member.outcome.map(MemberOutcome::as_str),
          reason: member.reason.map(SettleReason::as_str),
        }
      })
      .collect::<Vec<_>>();

    let details = SwitchDetails {
      switch_id: row.switch_id,
      arm: arm.as_str(),
      direction: direction_name(direction),
      slow_ms: self.slow_ms,
      start_reason: barrier.started.map(|start| start.reason.as_str()),
      command_to_group_start_ms: barrier.started.map(|start| start.at_ms),
      ticks_to_start: barrier.started.map(|start| start.tick),
      first_submit_ms: samples.first_submit_ms,
      first_motion_tick: samples.first_motion_tick,
      ticks: samples.ticks,
      submit_ms: Stats::from_samples(&samples.submits_ms),
      frame_intervals_ms: Stats::from_samples(&samples.intervals_ms),
      windows,
      last_dependency: barrier
        .last_dependency()
        .and_then(|(index, _)| self.fixtures.get(index))
        .map(|fixture| fixture.title.clone()),
      timeout_count: barrier.timeout_count(),
      abort_count: usize::from(aborted),
      duplicate_frames: samples.duplicate_frames,
      flush_failures: samples.flush_failures,
      pose_resyncs,
      outcome: outcome_name(outcome),
    };

    let end = if cancelled {
      SwitchEnd::Cancelled
    } else if let Some(reason) = &failure {
      SwitchEnd::Failed(reason.clone())
    } else {
      SwitchEnd::Completed
    };

    Ok(SwitchRecord {
      row,
      details,
      end,
      started: barrier.started,
      submits_ms: samples.submits_ms,
      intervals_ms: samples.intervals_ms,
      settle_ms: barrier
        .members
        .iter()
        .filter_map(|member| member.at_ms)
        .collect(),
      timeout_count: barrier.timeout_count(),
      abort_count: usize::from(aborted),
      duplicate_frames: samples.duplicate_frames,
      flush_failures: samples.flush_failures,
    })
  }

  /// Draws the start pose of the next switch where it is not drawn yet.
  ///
  /// At steady state every thumbnail is already at the pose, so only the
  /// first switch (or a resynced one) actually updates. Returns the number
  /// of thumbnails that were repositioned.
  fn ensure_from_pose(&mut self) -> Result<u32> {
    let mut resyncs = 0;

    for fixture in &mut self.fixtures {
      let wanted = fixture.from;
      let visible =
        visible_destination(wanted, fixture.source_size(), fixture.clip);

      if fixture.drawn == visible {
        continue;
      }

      fixture.drawn = draw_thumbnail(
        &self.overlay,
        fixture.thumbnail,
        wanted,
        fixture.source_size(),
        fixture.clip,
      )?;
      resyncs += 1;
    }

    Ok(resyncs)
  }

  /// Draws one frame of the running tween.
  ///
  /// # Errors
  ///
  /// Returns an error when a thumbnail update fails.
  fn draw_animated_frame(
    &mut self,
    started_at: QpcTick,
    command_at: QpcTick,
  ) -> Result<DrawnFrame> {
    let draw_at = self.qpc.now();
    let elapsed_ms = self.qpc.ms_between(started_at, draw_at);

    let linear = if self.duration_ms <= 0.0 {
      1.0
    } else {
      (elapsed_ms / self.duration_ms).clamp(0.0, 1.0)
    };
    let eased = GLIDE_CURVE.ease(linear);
    let finished = linear >= 1.0;

    let submit_start = self.qpc.now();
    let mut changed = false;

    for fixture in &mut self.fixtures {
      let destination = lerp_rect(fixture.from, fixture.to, eased);
      let visible = draw_thumbnail(
        &self.overlay,
        fixture.thumbnail,
        destination,
        fixture.source_size(),
        fixture.clip,
      )?;

      if visible != fixture.drawn {
        changed = true;
      }

      fixture.drawn = visible;
    }

    let submit_ms = self.qpc.ms_between(submit_start, self.qpc.now());

    Ok(DrawnFrame {
      at_ms: self.qpc.ms_between(command_at, draw_at),
      submit_ms,
      changed,
      finished,
    })
  }
}

/// An animated group that already started.
#[derive(Clone, Copy, Debug)]
struct Animation {
  /// QPC timestamp of the shared start of every member.
  started_at: QpcTick,

  /// Whether the tween reached its end.
  finished: bool,
}

impl Animation {
  /// Creates the animation of a started group.
  const fn new(started_at: QpcTick) -> Self {
    Self {
      started_at,
      finished: false,
    }
  }
}

/// Advances every member that is still waiting, one tick.
///
/// # Errors
///
/// Returns an error when a fixture window can no longer be read.
fn settle_pass(
  fixtures: &[Fixture],
  trackers: &mut [SettleTracker],
  barrier: &mut GroupBarrier,
  now_ms: f64,
) -> Result<()> {
  for (index, fixture) in fixtures.iter().enumerate() {
    if barrier.is_terminal(index) {
      continue;
    }

    let Some(tracker) = trackers.get_mut(index) else {
      continue;
    };

    let current = window_rect(fixture.window)
      .with_context(|| format!("read rect of {}", fixture.title))?;

    if let Some(reason) = tracker.observe(current, now_ms) {
      barrier.mark_terminal(index, reason, now_ms);
    }
  }

  Ok(())
}

/// Rectangle of a window in virtual-screen coordinates.
///
/// # Errors
///
/// Returns an error when the window no longer exists.
fn window_rect(window: HWND) -> Result<RECT> {
  let mut rect = RECT::default();

  // SAFETY: `rect` is a valid writable `RECT` and the handle is owned by
  // the fixture helper; an invalid handle fails instead of being
  // dereferenced.
  unsafe { GetWindowRect(window, &raw mut rect) }
    .map_err(|err| anyhow!("GetWindowRect: {err}"))?;

  Ok(rect)
}

/// Title of a window, or an empty string when it has none.
///
/// `GetWindowTextW` is not used: for windows of another process without a
/// caption it returns an empty string by design. An explicit `WM_GETTEXT`
/// with a timeout reaches `DefWindowProcW` of the fixture process instead
/// and cannot hang the probe on a busy owner.
fn window_title(window: HWND) -> String {
  let mut buffer = [0_u16; 256];
  let mut copied = 0_usize;

  // SAFETY: The buffer is valid for the whole synchronous call; the
  // window may belong to another process and is not dereferenced here.
  let delivered = unsafe {
    SendMessageTimeoutW(
      window,
      WM_GETTEXT,
      WPARAM(buffer.len()),
      LPARAM(buffer.as_mut_ptr() as isize),
      SMTO_ABORTIFHUNG,
      100,
      Some(&raw mut copied),
    )
  };

  if delivered.0 == 0 {
    return String::new();
  }

  let length = copied.min(buffer.len());

  String::from_utf16_lossy(&buffer[..length])
}

/// Parses a fixture title into `(workspace, index, is_slow)`.
fn parse_fixture_title(title: &str) -> Option<(u32, u32, bool)> {
  let rest = title.strip_prefix(FIXTURE_TITLE_PREFIX)?;
  let (workspace, rest) = rest.split_once("-i")?;

  let (index, is_slow) = match rest.strip_suffix("-slow") {
    Some(index) => (index, true),
    None => (rest, false),
  };

  Some((workspace.parse().ok()?, index.parse().ok()?, is_slow))
}

/// One fixture window discovered in the session.
struct DiscoveredFixture {
  /// Native window handle.
  window: HWND,

  /// Window title.
  title: String,

  /// Workspace ID painted by the fixture.
  workspace_id: u32,

  /// Index inside the workspace.
  index: u32,

  /// Whether the fixture defers its moves.
  is_slow: bool,

  /// Current rectangle.
  rect: RECT,
}

/// Collects the helper's fixture windows.
///
/// # Errors
///
/// Returns an error when the number of fixtures differs from the requested
/// count (e.g. stale fixtures of an earlier run), a title cannot be parsed
/// or a window rect cannot be read.
fn discover_fixtures(options: &Options) -> Result<Vec<DiscoveredFixture>> {
  let windows = fixtures::fixture_windows();
  let expected =
    usize::try_from(options.windows.max(1)).unwrap_or(usize::MAX);

  if windows.len() != expected {
    bail!(
      "expected {expected} fixture windows, found {} (stale fixtures of an \
       earlier run?)",
      windows.len()
    );
  }

  let mut discovered = Vec::with_capacity(windows.len());

  for window in windows {
    let title = window_title(window);
    let (workspace_id, index, is_slow) = parse_fixture_title(&title)
      .ok_or_else(|| {
        anyhow!("fixture window has an unexpected title: {title:?}")
      })?;
    let rect = window_rect(window)
      .with_context(|| format!("read rect of {title}"))?;

    discovered.push(DiscoveredFixture {
      window,
      title,
      workspace_id,
      index,
      is_slow,
      rect,
    });
  }

  discovered.sort_by_key(|found| (found.workspace_id, found.index));

  Ok(discovered)
}

/// Total number of switches (warm-ups plus measured).
///
/// # Errors
///
/// Returns an error when the requested count exceeds [`MAX_SWITCHES`].
fn total_switches(options: &Options) -> Result<usize> {
  let total =
    u64::from(options.warmups).saturating_add(u64::from(options.switches));
  let total = usize::try_from(total).unwrap_or(usize::MAX);

  if total > MAX_SWITCHES {
    bail!(
      "at most {MAX_SWITCHES} switches per run are supported, got {total}"
    );
  }

  Ok(total)
}

/// Bounds and work area of a monitor.
struct MonitorMetrics {
  /// Full monitor rectangle.
  bounds: RECT,

  /// Monitor rectangle minus the taskbar and app bars.
  work_area: RECT,
}

/// Reads the bounds and work area of the monitor that owns `window`.
///
/// # Errors
///
/// Returns an error when the monitor information cannot be read.
fn monitor_metrics(window: HWND) -> Result<MonitorMetrics> {
  // SAFETY: `MonitorFromWindow` accepts any handle and falls back to the
  // primary monitor; `info` is a valid writable `MONITORINFO` with its
  // size field set, as the API requires.
  unsafe {
    let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTOPRIMARY);
    let mut info = MONITORINFO {
      cbSize: size_of::<MONITORINFO>() as u32,
      ..Default::default()
    };

    if !GetMonitorInfoW(monitor, &raw mut info).as_bool() {
      return Err(anyhow!(
        "GetMonitorInfoW: {}",
        windows::core::Error::from_win32()
      ));
    }

    Ok(MonitorMetrics {
      bounds: info.rcMonitor,
      work_area: info.rcWork,
    })
  }
}

/// Visible destination of a thumbnail drawn at `destination`, or `None`
/// when it is fully clipped.
fn visible_destination(
  destination: RECT,
  source_size: (i32, i32),
  clip: RECT,
) -> Option<RECT> {
  clip_thumbnail(destination, source_size, clip)
    .map(|(visible, _)| visible)
}

/// Draws a 1:1 thumbnail at `destination`, clipped to `clip`.
///
/// Returns the visible destination, or `None` when the thumbnail was
/// hidden.
///
/// # Errors
///
/// Returns an error when the thumbnail properties cannot be updated.
fn draw_thumbnail(
  overlay: &ThumbnailOverlay,
  thumbnail: isize,
  destination: RECT,
  source_size: (i32, i32),
  clip: RECT,
) -> Result<Option<RECT>> {
  match clip_thumbnail(destination, source_size, clip) {
    Some((visible, source)) => {
      overlay.update(thumbnail, visible, source, 255, true)?;
      Ok(Some(visible))
    }
    None => {
      let (width, height) = source_size;
      let source = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
      };
      overlay.update(thumbnail, destination, source, 255, false)?;
      Ok(None)
    }
  }
}

/// Name of a slide direction for the report.
fn direction_name(direction: SlideDirection) -> &'static str {
  match direction {
    SlideDirection::Forward => "forward",
    SlideDirection::Backward => "backward",
  }
}

/// Name of a switch outcome for the report.
fn outcome_name(outcome: Outcome) -> &'static str {
  match outcome {
    Outcome::Completed => "completed",
    Outcome::Fallback => "fallback",
    Outcome::Cancelled => "cancelled",
    Outcome::Failed => "failed",
    Outcome::Timeout => "timeout",
  }
}

/// Monitor-sized popup that DWM thumbnails are drawn on.
///
/// Mirrors the production overlay
/// (`packages/wm-platform/src/platform_impl/windows/thumbnail_overlay.
/// rs`): a topmost, click-through, non-activating tool window without a
/// redirection bitmap that answers `WM_NCHITTEST` with `HTTRANSPARENT`, so
/// it can never take focus or intercept input. Thumbnail destinations are
/// relative to the monitor origin.
///
/// Dropping the overlay unregisters every thumbnail it registered and
/// destroys the window, so success, error and cancellation paths all
/// release the resources exactly once.
struct ThumbnailOverlay {
  /// Popup window.
  window: HWND,

  /// Top-left corner of the monitor, which the popup starts at.
  origin: (i32, i32),

  /// Every registered thumbnail ID, owned by the guard.
  thumbnails: Vec<isize>,
}

impl ThumbnailOverlay {
  /// Creates and shows the popup for `bounds`.
  ///
  /// # Errors
  ///
  /// Returns an error when the window class cannot be registered or the
  /// window cannot be created.
  fn create(bounds: RECT) -> Result<Self> {
    register_overlay_class()?;

    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width <= 0 || height <= 0 {
      bail!("thumbnail overlay has an empty rect: {width}x{height}");
    }

    // SAFETY: The module instance belongs to this process, the class was
    // registered above and the window is created on this thread.
    unsafe {
      let instance = GetModuleHandleW(None)
        .map_err(|err| anyhow!("GetModuleHandleW: {err}"))?;

      let window = CreateWindowExW(
        WS_EX_NOREDIRECTIONBITMAP
          | WS_EX_TRANSPARENT
          | WS_EX_TOPMOST
          | WS_EX_TOOLWINDOW
          | WS_EX_NOACTIVATE,
        THUMBNAIL_OVERLAY_CLASS,
        w!("wa2-thumbnail-overlay"),
        WS_POPUP,
        bounds.left,
        bounds.top,
        width,
        height,
        None,
        None,
        instance,
        None,
      );

      if window.0 == 0 {
        return Err(anyhow!(
          "CreateWindowExW(thumbnail overlay): {}",
          windows::core::Error::from_win32()
        ));
      }

      let _ = ShowWindow(window, SW_SHOWNOACTIVATE);

      Ok(Self {
        window,
        origin: (bounds.left, bounds.top),
        thumbnails: Vec::new(),
      })
    }
  }

  /// Registers a live thumbnail of `source`.
  ///
  /// # Errors
  ///
  /// Returns an error when DWM rejects the window pair.
  fn register(&mut self, source: HWND) -> Result<isize> {
    // SAFETY: Both handles are window handles; DWM validates them and
    // returns an error for invalid ones.
    let thumbnail =
      unsafe { DwmRegisterThumbnail(self.window, source) }
        .map_err(|err| anyhow!("DwmRegisterThumbnail: {err}"))?;

    self.thumbnails.push(thumbnail);

    Ok(thumbnail)
  }

  /// Positions a registered thumbnail.
  ///
  /// # Errors
  ///
  /// Returns an error when DWM rejects the properties.
  fn update(
    &self,
    thumbnail: isize,
    destination: RECT,
    source: RECT,
    opacity: u8,
    is_visible: bool,
  ) -> Result<()> {
    let (origin_x, origin_y) = self.origin;

    let destination = RECT {
      left: destination.left - origin_x,
      top: destination.top - origin_y,
      right: destination.right - origin_x,
      bottom: destination.bottom - origin_y,
    };

    let properties = DWM_THUMBNAIL_PROPERTIES {
      dwFlags: DWM_TNP_RECTDESTINATION
        | DWM_TNP_RECTSOURCE
        | DWM_TNP_OPACITY
        | DWM_TNP_VISIBLE
        | DWM_TNP_SOURCECLIENTAREAONLY,
      rcDestination: destination,
      rcSource: source,
      opacity,
      fVisible: BOOL::from(is_visible),
      fSourceClientAreaOnly: BOOL::from(false),
    };

    // SAFETY: `properties` is a fully initialized struct that outlives the
    // call, and the thumbnail ID was returned by DWM.
    unsafe {
      DwmUpdateThumbnailProperties(thumbnail, &raw const properties)
    }
    .map_err(|err| anyhow!("DwmUpdateThumbnailProperties: {err}"))
  }

  /// Extended window style of the popup, recorded to prove that it is
  /// click-through and non-activating.
  fn ex_style(&self) -> isize {
    // SAFETY: Reading a style of a window owned by this thread is safe.
    unsafe { GetWindowLongPtrW(self.window, GWL_EXSTYLE) }
  }
}

impl Drop for ThumbnailOverlay {
  /// Unregisters every thumbnail and destroys the popup on its owner
  /// thread.
  fn drop(&mut self) {
    for thumbnail in self.thumbnails.drain(..) {
      // SAFETY: The IDs were returned by `DwmRegisterThumbnail` and are
      // released exactly once here.
      if let Err(err) = unsafe { DwmUnregisterThumbnail(thumbnail) } {
        eprintln!("wa2: unregister thumbnail: {err}");
      }
    }

    // SAFETY: The window was created on this thread and is destroyed once.
    if let Err(err) = unsafe { DestroyWindow(self.window) } {
      eprintln!("wa2: destroy thumbnail overlay: {err}");
    }
  }
}

/// Registers the thumbnail popup class once per process.
///
/// # Errors
///
/// Returns an error when the class cannot be registered.
fn register_overlay_class() -> Result<()> {
  if THUMBNAIL_OVERLAY_REGISTERED.load(AtomicOrdering::Acquire) {
    return Ok(());
  }

  // SAFETY: The class is registered with this process's module instance
  // and the window procedure has the required signature.
  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| anyhow!("GetModuleHandleW: {err}"))?;
    let class = WNDCLASSW {
      lpszClassName: THUMBNAIL_OVERLAY_CLASS,
      lpfnWndProc: Some(thumbnail_overlay_proc),
      hInstance: instance.into(),
      ..Default::default()
    };

    if RegisterClassW(&raw const class) == 0 {
      return Err(anyhow!(
        "RegisterClassW(thumbnail overlay): {}",
        windows::core::Error::from_win32()
      ));
    }
  }

  THUMBNAIL_OVERLAY_REGISTERED.store(true, AtomicOrdering::Release);

  Ok(())
}

/// Window procedure of the thumbnail popup.
///
/// The popup is transparent to hit tests so it can never intercept input.
unsafe extern "system" fn thumbnail_overlay_proc(
  window: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match message {
    WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
    WM_PAINT => {
      // Validate the update region even though the window paints nothing;
      // otherwise `WM_PAINT` is synthesized again forever.
      let mut paint = PAINTSTRUCT::default();
      let _ = BeginPaint(window, &raw mut paint);
      let _ = EndPaint(window, &raw const paint);
      LRESULT(0)
    }
    WM_ERASEBKGND => LRESULT(1),
    _ => DefWindowProcW(window, message, wparam, lparam),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Builds a rect from its edges.
  fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
      left,
      top,
      right,
      bottom,
    }
  }

  /// Independent bisection reference for the easing curve.
  fn reference_ease(curve: (f64, f64, f64, f64), progress: f64) -> f64 {
    let (x1, y1, x2, y2) = curve;
    let sample = |p1: f64, p2: f64, t: f64| {
      let u = 1.0 - t;
      3.0 * u * u * t * p1 + 3.0 * u * t * t * p2 + t * t * t
    };

    let mut low = 0.0;
    let mut high = 1.0;
    for _ in 0..64 {
      let mid = f64::midpoint(low, high);
      if sample(x1, x2, mid) < progress {
        low = mid;
      } else {
        high = mid;
      }
    }

    sample(y1, y2, f64::midpoint(low, high))
  }

  #[test]
  fn parses_fixture_titles() {
    assert_eq!(
      parse_fixture_title("wa2-fixture-ws1-i0"),
      Some((1, 0, false))
    );
    assert_eq!(
      parse_fixture_title("wa2-fixture-ws2-i3-slow"),
      Some((2, 3, true))
    );
    assert_eq!(
      parse_fixture_title("wa2-fixture-ws10-i12"),
      Some((10, 12, false))
    );
    assert_eq!(parse_fixture_title("other"), None);
    assert_eq!(parse_fixture_title("wa2-fixture-ws1-iX"), None);
    assert_eq!(parse_fixture_title("wa2-fixture-ws-i0"), None);
  }

  #[test]
  fn glide_curve_matches_an_independent_solver() {
    let curve = (
      GLIDE_CURVE.x1,
      GLIDE_CURVE.y1,
      GLIDE_CURVE.x2,
      GLIDE_CURVE.y2,
    );

    for step in 1..100 {
      let progress = f64::from(step) / 100.0;
      let expected = reference_ease(curve, progress);
      let actual = GLIDE_CURVE.ease(progress);

      assert!(
        (actual - expected).abs() < 1e-6,
        "ease({progress}) = {actual}, expected {expected}"
      );
    }
  }

  #[test]
  fn glide_curve_is_monotone_and_bounded() {
    let mut previous = 0.0;

    for step in 0..=1000 {
      let eased = GLIDE_CURVE.ease(f64::from(step) / 1000.0);

      assert!((0.0..=1.0).contains(&eased), "ease({step}) = {eased}");
      assert!(eased >= previous - 1e-12, "not monotone at {step}");

      previous = eased;
    }

    assert_eq!(GLIDE_CURVE.ease(0.0), 0.0);
    assert_eq!(GLIDE_CURVE.ease(1.0), 1.0);
    assert_eq!(GLIDE_CURVE.ease(-1.0), 0.0);
    assert_eq!(GLIDE_CURVE.ease(2.0), 1.0);
  }

  #[test]
  fn lerp_rect_rounds_half_away_from_zero() {
    let from = rect(0, 0, 100, 100);
    let to = rect(10, 0, 110, 100);

    assert_eq!(lerp_rect(from, to, 0.0), from);
    assert_eq!(lerp_rect(from, to, 1.0), to);
    assert_eq!(lerp_rect(from, to, 0.5), rect(5, 0, 105, 100));

    // 2.5 rounds up, -7.5 rounds down.
    assert_eq!(lerp_rect(from, to, 0.25), rect(3, 0, 103, 100));
    let negative_from = rect(-10, 0, 90, 100);
    let negative_to = rect(0, 0, 100, 100);
    assert_eq!(
      lerp_rect(negative_from, negative_to, 0.25),
      rect(-8, 0, 93, 100)
    );
  }

  #[test]
  fn slides_match_the_strip_geometry() {
    let monitor_origin = -1920;
    let monitor_width = 1920;
    let distance = monitor_width + SLIDE_MARGIN_PX;

    let window = rect(monitor_origin, 100, monitor_origin + 200, 300);

    for direction in [SlideDirection::Forward, SlideDirection::Backward] {
      // Forward moves the strip left, backward moves it right.
      let sign = match direction {
        SlideDirection::Forward => -1,
        SlideDirection::Backward => 1,
      };
      let outgoing_to = translated(window, sign * distance);
      let incoming_from = translated(window, -sign * distance);

      for step in 0..=200 {
        let progress = f64::from(step) / 200.0;
        let (out_x, in_x) = crate::geometry::slide_offsets(
          monitor_origin,
          monitor_width,
          SLIDE_MARGIN_PX,
          progress,
          direction,
        );

        assert_eq!(
          lerp_rect(window, outgoing_to, progress).left,
          out_x,
          "outgoing at {progress} ({direction:?})"
        );
        assert_eq!(
          lerp_rect(incoming_from, window, progress).left,
          in_x,
          "incoming at {progress} ({direction:?})"
        );
        // The incoming strip is one distance behind the outgoing one in
        // the direction of travel.
        assert_eq!(out_x - in_x, sign * distance);
      }
    }
  }

  #[test]
  fn steady_offsets_put_the_displayed_workspace_at_the_origin() {
    let distance = 1984;

    assert_eq!(steady_offset(0, 0, distance), 0);
    assert_eq!(steady_offset(1, 0, distance), distance);
    assert_eq!(steady_offset(0, 1, distance), -distance);
    assert_eq!(steady_offset(1, 1, distance), 0);
  }

  #[test]
  fn monitor_clip_follows_the_planner_rules() {
    let bounds = rect(0, 0, 1920, 1200);
    let work_area = rect(0, 40, 1920, 1160);

    // A tiled window stays inside the work area.
    assert_eq!(
      monitor_clip(rect(100, 100, 500, 500), work_area, bounds),
      work_area
    );

    // A fullscreen window expands the clip to the whole monitor.
    assert_eq!(
      monitor_clip(bounds, work_area, bounds),
      bounds,
      "fullscreen target"
    );

    // A target outside the monitor still unions into the clip, so the
    // result is the work area widened to the monitor bounds where the
    // target reaches past it.
    assert_eq!(
      monitor_clip(rect(2000, 2000, 2200, 2200), work_area, bounds),
      rect(0, 40, 1920, 1200)
    );

    // Negative origins work the same way.
    let bounds = rect(-1920, 0, 0, 1200);
    let work_area = rect(-1920, 40, 0, 1160);
    assert_eq!(
      monitor_clip(rect(-1800, 100, -1000, 500), work_area, bounds),
      work_area
    );
  }

  #[test]
  fn thumbnail_clipping_is_proportional() {
    let destination = rect(10, 10, 110, 60);

    // Fully visible: source is the whole window.
    assert_eq!(
      clip_thumbnail(destination, (200, 100), rect(0, 0, 1000, 1000)),
      Some((destination, rect(0, 0, 200, 100)))
    );

    // The right half is outside the clip: the source keeps its left half.
    assert_eq!(
      clip_thumbnail(destination, (200, 100), rect(0, 0, 60, 1000)),
      Some((rect(10, 10, 60, 60), rect(0, 0, 100, 100)))
    );

    // Fully clipped and degenerate inputs have no visible thumbnail.
    assert_eq!(
      clip_thumbnail(destination, (200, 100), rect(200, 200, 300, 300)),
      None
    );
    assert_eq!(
      clip_thumbnail(rect(0, 0, 0, 10), (200, 100), rect(0, 0, 10, 10)),
      None
    );
    assert_eq!(
      clip_thumbnail(destination, (0, 0), rect(0, 0, 1000, 1000)),
      None
    );
  }

  #[test]
  fn a1_never_starts_later_than_a() {
    let choices: [Option<u32>; 5] =
      [None, Some(0), Some(1), Some(3), Some(6)];
    let timeout_tick = 4;

    for first in choices {
      for second in choices {
        for third in choices {
          let settle = [first, second, third];
          let a = simulate_group(
            TickOrder::StartThenSettle,
            &settle,
            timeout_tick,
            16,
          )
          .expect("arm A starts");
          let a1 = simulate_group(
            TickOrder::SettleThenStart,
            &settle,
            timeout_tick,
            16,
          )
          .expect("arm A1 starts");

          assert!(
            a1.tick <= a.tick,
            "{settle:?}: A1 started at {} after A at {}",
            a1.tick,
            a.tick
          );
          assert_eq!(a1.reason, a.reason, "{settle:?}");
        }
      }
    }
  }

  #[test]
  fn a1_starts_one_tick_earlier_when_the_last_member_settles_mid_tick() {
    // The first member is ready immediately; the last one settles during
    // the settle pass of tick 3.
    let settle = [Some(0), Some(3)];

    let a = simulate_group(TickOrder::StartThenSettle, &settle, 50, 16)
      .expect("arm A starts");
    let a1 = simulate_group(TickOrder::SettleThenStart, &settle, 50, 16)
      .expect("arm A1 starts");

    assert_eq!(a.tick, 4);
    assert_eq!(a1.tick, 3);
    assert_eq!(a1.tick + 1, a.tick);
  }

  #[test]
  fn the_group_starts_at_most_once() {
    let mut barrier = GroupBarrier::new(1);
    barrier.mark_terminal(0, SettleReason::AtTarget, 1.0);

    let first = barrier.try_start(2, 2.0);
    assert_eq!(first.map(|start| start.tick), Some(2));

    assert!(barrier.try_start(3, 3.0).is_none());
    assert!(barrier.try_start(4, 4.0).is_none());
    assert_eq!(barrier.started.map(|start| start.tick), Some(2));

    // A barrier that is not complete does not start at all.
    let mut barrier = GroupBarrier::new(2);
    barrier.mark_terminal(0, SettleReason::AtTarget, 1.0);
    assert!(barrier.try_start(2, 2.0).is_none());
  }

  #[test]
  fn a_timeout_is_not_readiness() {
    // A member that never settles is carried along by the timeout, in both
    // arms, and the start says so.
    let a = simulate_group(TickOrder::StartThenSettle, &[None], 2, 8)
      .expect("arm A starts");
    let a1 = simulate_group(TickOrder::SettleThenStart, &[None], 2, 8)
      .expect("arm A1 starts");

    assert_eq!(a1.tick, 2);
    assert_eq!(a.tick, 3);
    assert_eq!(a.reason, StartReason::SettleTimeout);
    assert_eq!(a1.reason, StartReason::SettleTimeout);

    let mut barrier = GroupBarrier::new(1);
    barrier.mark_terminal(0, SettleReason::TimedOut, 2.0);
    let start =
      barrier.try_start(2, 2.0).expect("a timed out group starts");

    assert_eq!(start.reason, StartReason::SettleTimeout);
    assert_eq!(barrier.members[0].outcome, Some(MemberOutcome::TimedOut));
    assert_ne!(barrier.members[0].outcome, Some(MemberOutcome::Settled));
    assert_eq!(barrier.timeout_count(), 1);

    // A member that reaches its target on the timeout tick is settled and
    // starts as ready.
    let start =
      simulate_group(TickOrder::SettleThenStart, &[Some(2)], 2, 8)
        .expect("arm A1 starts");
    assert_eq!(start.reason, StartReason::Ready);
  }

  #[test]
  fn settle_tracker_settles_on_target() {
    let target = rect(100, 0, 200, 100);
    let initial = rect(0, 0, 100, 100);
    let mut tracker = SettleTracker::new(target, initial, 0.0, 250.0);

    assert_eq!(
      tracker.observe(initial, 0.0),
      None,
      "a window that has not moved is not settled"
    );
    assert_eq!(
      tracker.observe(target, 16.0),
      Some(SettleReason::AtTarget)
    );
    assert_eq!(
      tracker.observe(target, 32.0),
      Some(SettleReason::AtTarget),
      "the final reason never changes"
    );
  }

  #[test]
  fn settle_tracker_times_out_without_motion() {
    let target = rect(100, 0, 200, 100);
    let initial = rect(0, 0, 100, 100);
    let mut tracker = SettleTracker::new(target, initial, 0.0, 250.0);

    assert_eq!(tracker.observe(initial, 100.0), None);
    assert_eq!(tracker.observe(initial, 249.0), None);
    assert_eq!(
      tracker.observe(initial, 250.0),
      Some(SettleReason::TimedOut)
    );
  }

  #[test]
  fn settle_tracker_settles_after_stable_frames() {
    let target = rect(100, 0, 200, 100);
    let initial = rect(0, 0, 100, 100);
    let mut tracker = SettleTracker::new(target, initial, 0.0, 250.0);
    let stale = rect(50, 0, 150, 100);

    assert_eq!(tracker.observe(stale, 0.0), None);
    assert_eq!(tracker.observe(stale, 16.0), None);
    assert_eq!(tracker.observe(stale, 32.0), None);
    assert_eq!(tracker.observe(stale, 48.0), Some(SettleReason::Stable));
  }

  #[test]
  fn arm_schedule_is_balanced() {
    let schedule = ArmSchedule::balanced(10);
    let a = schedule.arms.iter().filter(|arm| **arm == Arm::A).count();
    let a1 = schedule.arms.iter().filter(|arm| **arm == Arm::A1).count();

    assert_eq!(a, 5);
    assert_eq!(a1, 5);

    // The order inside a pair swaps on every second block.
    assert_eq!(&schedule.arms[0..2], &[Arm::A, Arm::A1]);
    assert_eq!(&schedule.arms[2..4], &[Arm::A1, Arm::A]);
    assert_eq!(&schedule.arms[4..6], &[Arm::A, Arm::A1]);
  }

  #[test]
  fn both_arms_see_both_directions() {
    // Directions alternate per switch, like the workspace slides.
    let schedule = ArmSchedule::balanced(8);
    let mut seen = [(false, false); 2];

    for (index, arm) in schedule.arms.iter().enumerate() {
      let entry = &mut seen[arm.index()];
      if index % 2 == 0 {
        entry.0 = true;
      } else {
        entry.1 = true;
      }
    }

    assert!(seen.iter().all(|(forward, backward)| *forward && *backward));
  }
}
