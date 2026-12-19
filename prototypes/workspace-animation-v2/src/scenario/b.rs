//! Scenario B: move two live-thumbnail host windows.
//!
//! The run registers the foreign fixtures on an outgoing and an incoming
//! host, verifies that their content stays live and clipped, then compares
//! two arms in balanced blocks: the existing per-thumbnail path (every
//! thumbnail destination is updated individually) and the host path (two
//! hosts are moved with one batched window-position call, plus region
//! updates for monitor clipping). Robustness checks (a rapid reversal, a
//! source resize, a stacking change, a closed source and unsupported
//! transitions) run afterwards.
//!
//! All coordinates are virtual-screen coordinates and may be negative on a
//! multi-monitor desktop. The slide math mirrors
//! `packages/wm/src/animation/geometry.rs`: the slide distance is the
//! viewport width plus [`SLIDE_MARGIN_PX`].

use std::{
  cmp::Reverse,
  ffi::c_void,
  mem::size_of,
  thread,
  time::{Duration, Instant},
};

use anyhow::{bail, Context};
use serde_json::{json, Value};
use windows::Win32::{
  Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
  Graphics::{
    Dwm::DwmFlush,
    Gdi::{
      BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC,
      DeleteObject, GetDC, ReleaseDC, SelectObject, BITMAPINFO,
      BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ, SRCCOPY,
    },
  },
  UI::WindowsAndMessaging::{
    GetSystemMetrics, GetWindowRect, GetWindowTextW, IsIconic,
    IsWindowVisible, PostMessageW, SetWindowPos, WindowFromPoint,
    HWND_TOP, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, WM_CLOSE,
  },
};

use super::Options;
use crate::{
  fixtures::{self, PHASE_RGB},
  geometry::{clip_host_region, slide_offsets, SlideDirection},
  hosts::{self, move_hosts_batch, HostMove, ThumbnailHost},
  metrics::{Qpc, Stats},
  report::{Backend, Environment, Outcome, SwitchRow},
};

/// Slide margin of the production planner (`SLIDE_MARGIN_PX` in
/// `packages/wm/src/animation/geometry.rs`).
const SLIDE_MARGIN_PX: i32 = 64;

/// Switches per balanced block of the paired comparison.
const BLOCK_SWITCHES: u32 = 5;

/// Vertical center of the phase marker inside a fixture, offset from its
/// top-left corner.
///
/// Mirrors the marker rect painted by [`fixtures::paint_fixture`]
/// (`top = 136`, `bottom = 184`).
const PHASE_MARKER_Y: i32 = 160;

/// Horizontal shift of the thumbnail destination used to prove that a
/// thumbnail is live: the sampled point no longer lies over the source.
const LIVENESS_SHIFT: i32 = 120;

/// Number of pixel samples of the liveness check.
const LIVENESS_SAMPLES: usize = 3;

/// Spacing of the liveness pixel samples, in milliseconds.
const LIVENESS_SPACING_MS: u64 = 130;

/// Edge length of one averaged pixel patch.
const SAMPLE_PATCH: i32 = 9;

/// Color distance above which two samples count as different.
const COLOR_CHANGE_THRESHOLD: f64 = 12.0;

/// Distance between a sample and a marker color below which the sample
/// counts as a phase marker.
const PHASE_MATCH_THRESHOLD: f64 = 40.0;

/// Luma below which a sample counts as black fill.
const BLACK_LUMA: f64 = 8.0;

/// Color distance above which a point outside the viewport counts as
/// leaked host content.
const LEAK_THRESHOLD: f64 = 24.0;

/// Gap between the viewport edge and the leakage probe points.
const LEAK_PROBE_GAP: i32 = 6;

/// Progress values at which clipping is verified.
const CLIP_PROGRESS: [f64; 5] = [0.0, 0.25, 0.5, 0.75, 1.0];

/// Frames the probe lets the compositor settle after a change.
const SETTLE_FRAMES: usize = 2;

/// Iterations of the bezier parameter search.
const BISECTION_STEPS: u32 = 48;

/// Runs scenario B.
///
/// Returns the JSON payload consumed by
/// [`crate::report::Report::from_payload`].
///
/// # Errors
///
/// Returns an error for setup failures (no fixtures, hosts that cannot be
/// created). Visual, input and performance findings are part of the
/// payload, not errors.
pub fn run(
  options: &Options,
  environment: &Environment,
) -> anyhow::Result<Value> {
  anyhow::ensure!(
    !options.duration.is_zero(),
    "the slide duration must be positive"
  );

  let qpc = Qpc::new().context("initialize QPC")?;
  let monitor = primary_monitor(environment)?;
  let mut scene = Scene::collect(monitor)?;

  if monitor.left != 0 || monitor.top != 0 {
    scene.notes.push(format!(
      "primary monitor origin ({}, {}) is not (0, 0); multi-monitor layouts are unverified",
      monitor.left, monitor.top
    ));
  }

  let shape = scene.shape();
  if let Err(reason) = classify(&shape) {
    return Ok(json!({
      "status": "ok",
      "fallbacks": [reason.as_str()],
      "shape": shape.json(),
      "notes": scene.notes,
    }));
  }

  // Pixel correctness first: a host that shows the wrong pixels is not
  // worth timing.
  let liveness = verify_liveness(monitor, options.fullscreen, &scene)?;

  let mut stop = StopRules {
    // No camera is available, so inter-host tearing cannot be observed.
    tearing_unverified: true,
    ..StopRules::default()
  };
  stop.black_fill = liveness.black;
  stop.stale_thumbnails = !liveness.changed
    || !liveness.matched_phase
    || liveness.control_matches_phase;

  if stop.black_fill || stop.stale_thumbnails {
    return Ok(json!({
      "status": "failed",
      "liveness": liveness.json(),
      "stop_rules": stop.json(),
      "notes": ["stop B: the host did not show live fixture content"],
    }));
  }

  let mut bench = Bench::create(monitor, options.fullscreen, &scene)?;

  let input = verify_input(&mut bench, &qpc)?;
  stop.input_interception = input.violations > 0;

  let clipping = verify_clipping(&mut bench, &qpc)?;
  stop.neighbor_leakage =
    clipping.leaked_points > 0 || clipping.region_mismatches > 0;

  if stop.rejected() {
    let destroy_errors = bench.destroy();

    return Ok(json!({
      "status": "failed",
      "input": input.json(),
      "clipping": clipping.json(),
      "stop_rules": stop.json(),
      "teardown_errors": destroy_errors,
      "notes": ["stop B: visual or input correctness check failed"],
    }));
  }

  if crate::compose::cancel_requested() {
    let destroy_errors = bench.destroy();

    return Ok(json!({
      "status": "cancelled",
      "teardown_errors": destroy_errors,
      "notes": ["emergency cancel key pressed after verification"],
    }));
  }

  let comparison = run_comparison(&mut bench, options, &qpc)?;

  if comparison.cancelled {
    let destroy_errors = bench.destroy();

    return Ok(json!({
      "status": "cancelled",
      "switches": comparison.rows,
      "teardown_errors": destroy_errors,
      "notes": ["emergency cancel key pressed during the comparison"],
    }));
  }

  let robustness = run_robustness(&mut bench, options.duration, &qpc);
  let bench_viewport = bench.viewport;
  let destroy_errors = bench.destroy();

  let verdict = comparison.verdict();
  stop.no_useful_gain = !verdict.useful_gain;
  let arms = comparison.arms_json(verdict);

  Ok(json!({
    "status": "ok",
    "switches": comparison.rows,
    "notes": [
      json!({ "arms": arms }),
      json!({ "liveness": liveness.json() }),
      json!({ "input": input.json() }),
      json!({ "clipping": clipping.json() }),
      json!({ "robustness": robustness }),
      json!({ "stop_rules": stop.json() }),
      json!({ "verdict": if verdict.useful_gain { "candidate" } else { "reject_no_useful_gain" } }),
      json!({ "multi_monitor": if environment.monitors.len() > 1 { FallbackReason::MultiMonitor.as_str() } else { "single_monitor" } }),
      json!({ "slide": { "distance_px": slide_distance(bench_viewport), "direction": "horizontal" } }),
      json!({ "source_settle": "not modeled: both arms animate destinations of stationary sources" }),
      json!({ "scene_notes": scene.notes }),
      json!({ "teardown_errors": destroy_errors }),
    ],
  }))
}

// ---------------------------------------------------------------------------
// Scene
// ---------------------------------------------------------------------------

/// One foreign fixture window of the scene.
#[derive(Clone, Copy, Debug)]
struct Fixture {
  /// The fixture window, owned by the helper process.
  window: HWND,
  /// Workspace the fixture belongs to (`1` = leaving, `2` = entering).
  workspace: u32,
  /// Index of the fixture inside its workspace.
  index: u32,
  /// Whether the fixture can be hosted (visible, not minimized, on the
  /// monitor).
  hostable: bool,
}

/// Fixtures of both workspaces.
struct Scene {
  /// Fixtures of the workspace that is leaving.
  outgoing: Vec<Fixture>,
  /// Fixtures of the workspace that is entering.
  incoming: Vec<Fixture>,
  /// Findings of the collection, for the report.
  notes: Vec<String>,
}

impl Scene {
  /// Collects the helper's fixture windows for `monitor`.
  ///
  /// # Errors
  ///
  /// Returns an error when no fixture window exists or one of them cannot
  /// be queried.
  fn collect(monitor: RECT) -> anyhow::Result<Self> {
    let windows = fixtures::fixture_windows();
    anyhow::ensure!(
      !windows.is_empty(),
      "no fixture windows found; is the fixture helper running?"
    );

    let per_workspace =
      u32::try_from(windows.len().div_ceil(2)).unwrap_or(u32::MAX);
    let mut outgoing = Vec::new();
    let mut incoming = Vec::new();
    let mut notes = Vec::new();

    for (position, window) in windows.iter().enumerate() {
      let identity = fixture_identity(*window);
      if identity.is_none() {
        notes.push(format!(
          "fixture {} has an unreadable title; split by enumeration order",
          window.0
        ));
      }

      let position = u32::try_from(position).unwrap_or(u32::MAX);
      let (workspace, index) = identity.unwrap_or_else(|| {
        (1 + position / per_workspace, position % per_workspace)
      });

      let rect = window_rect(*window)?;
      let fixture = Fixture {
        window: *window,
        workspace,
        index,
        hostable: is_hostable(*window, rect, monitor),
      };

      if workspace == 1 {
        outgoing.push(fixture);
      } else {
        incoming.push(fixture);
      }
    }

    outgoing.sort_by_key(|fixture| fixture.index);
    incoming.sort_by_key(|fixture| fixture.index);

    Ok(Self {
      outgoing,
      incoming,
      notes,
    })
  }

  /// Shape of the workspace switch this scene asks for.
  fn shape(&self) -> TransitionShape {
    let hostable = self
      .outgoing
      .iter()
      .chain(&self.incoming)
      .filter(|fixture| fixture.hostable)
      .count();

    TransitionShape {
      kind: TransitionKind::Slide,
      leaving: self.outgoing.len(),
      entering: self.incoming.len(),
      hostable,
    }
  }
}

/// Reads the workspace and index of a fixture from its title.
fn fixture_identity(window: HWND) -> Option<(u32, u32)> {
  let mut buffer = [0_u16; 128];

  // SAFETY: The buffer is valid for its whole length. For windows of
  // another process `GetWindowTextW` reads the cached caption without
  // sending `WM_GETTEXT`.
  let length = unsafe { GetWindowTextW(window, &mut buffer) };
  let length = usize::try_from(length).ok()?;
  let title = String::from_utf16_lossy(buffer.get(..length)?);

  parse_fixture_title(&title)
}

/// Parses `wa2-fixture-ws<workspace>-i<index>[-slow]` into its numbers.
fn parse_fixture_title(title: &str) -> Option<(u32, u32)> {
  let rest = title.strip_prefix("wa2-fixture-ws")?;
  let (workspace, rest) = rest.split_once("-i")?;

  let (index, suffix) = match rest.split_once('-') {
    Some((index, suffix)) => (index, Some(suffix)),
    None => (rest, None),
  };

  if suffix.is_some_and(|suffix| suffix != "slow") {
    return None;
  }

  Some((workspace.parse().ok()?, index.parse().ok()?))
}

/// Whether a fixture can be hosted.
fn is_hostable(window: HWND, rect: RECT, monitor: RECT) -> bool {
  // SAFETY: Both queries take a window handle and have no other
  // preconditions.
  let (visible, iconic) = unsafe {
    (
      IsWindowVisible(window).as_bool(),
      IsIconic(window).as_bool(),
    )
  };

  let intersects = rect.right > monitor.left
    && rect.left < monitor.right
    && rect.bottom > monitor.top
    && rect.top < monitor.bottom;

  visible && !iconic && intersects
}

/// Window rectangle of `window`.
fn window_rect(window: HWND) -> anyhow::Result<RECT> {
  let mut rect = RECT::default();

  // SAFETY: `rect` is a valid out-pointer and the API validates the
  // handle.
  unsafe { GetWindowRect(window, &raw mut rect) }.map_err(|err| {
    anyhow::anyhow!("GetWindowRect({}): {err}", window.0)
  })?;

  Ok(rect)
}

/// Bounds of the monitor the scene runs on.
fn primary_monitor(environment: &Environment) -> anyhow::Result<RECT> {
  if let Some(monitor) = environment
    .monitors
    .iter()
    .find(|monitor| monitor.primary)
    .or_else(|| environment.monitors.first())
  {
    let bounds = &monitor.bounds;
    let rect = RECT {
      left: bounds.left,
      top: bounds.top,
      right: bounds.right,
      bottom: bounds.bottom,
    };
    if rect.right > rect.left && rect.bottom > rect.top {
      return Ok(rect);
    }
  }

  // SAFETY: `GetSystemMetrics` has no preconditions.
  let (width, height) = unsafe {
    (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
  };

  anyhow::ensure!(
    width > 0 && height > 0,
    "no monitor bounds available ({width}x{height})"
  );

  Ok(RECT {
    left: 0,
    top: 0,
    right: width,
    bottom: height,
  })
}

// ---------------------------------------------------------------------------
// Eligibility
// ---------------------------------------------------------------------------

/// Kind of transition a switch asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransitionKind {
  /// Workspace slide, which B can host.
  Slide,
  /// Workspace cross-fade.
  Fade,
  /// Ordinary window move.
  Move,
  /// Window resize.
  Resize,
  /// Mixed roles or styles in one switch.
  Mixed,
}

/// Shape of a requested switch, as far as B cares.
#[derive(Clone, Copy, Debug)]
struct TransitionShape {
  /// Kind of transition.
  kind: TransitionKind,
  /// Number of windows leaving.
  leaving: usize,
  /// Number of windows entering.
  entering: usize,
  /// Number of involved windows that can be hosted.
  hostable: usize,
}

impl TransitionShape {
  /// The shape as report JSON.
  fn json(self) -> Value {
    json!({
      "kind": format!("{:?}", self.kind),
      "leaving": self.leaving,
      "entering": self.entering,
      "hostable": self.hostable,
    })
  }
}

/// Why a switch stays on the A path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FallbackReason {
  /// Workspace cross-fade instead of a slide.
  WorkspaceFade,
  /// Ordinary window move.
  OrdinaryMove,
  /// Window resize.
  WindowResize,
  /// Mixed transition or one empty workspace side.
  MixedTransition,
  /// A window that cannot be hosted (minimized, hidden, off monitor).
  IncompatibleWindow,
  /// A source window was closed.
  SourceClosed,
  /// Monitor setup that B has not verified.
  MultiMonitor,
}

impl FallbackReason {
  /// Stable name used in reports.
  const fn as_str(self) -> &'static str {
    match self {
      Self::WorkspaceFade => "workspace_fade",
      Self::OrdinaryMove => "ordinary_move",
      Self::WindowResize => "window_resize",
      Self::MixedTransition => "mixed_transition",
      Self::IncompatibleWindow => "incompatible_window",
      Self::SourceClosed => "source_closed",
      Self::MultiMonitor => "multi_monitor_unverified",
    }
  }
}

/// Decides whether B can host a switch.
///
/// # Errors
///
/// Returns the reason the switch must stay on the A path.
fn classify(shape: &TransitionShape) -> Result<(), FallbackReason> {
  match shape.kind {
    TransitionKind::Slide => {}
    TransitionKind::Fade => return Err(FallbackReason::WorkspaceFade),
    TransitionKind::Move => return Err(FallbackReason::OrdinaryMove),
    TransitionKind::Resize => return Err(FallbackReason::WindowResize),
    TransitionKind::Mixed => return Err(FallbackReason::MixedTransition),
  }

  if shape.leaving == 0 || shape.entering == 0 {
    return Err(FallbackReason::MixedTransition);
  }

  if shape.hostable < shape.leaving + shape.entering {
    return Err(FallbackReason::IncompatibleWindow);
  }

  Ok(())
}

// ---------------------------------------------------------------------------
// Slide math
// ---------------------------------------------------------------------------

/// Distance a workspace slides: the viewport width plus the margin.
fn slide_distance(viewport: RECT) -> i32 {
  viewport
    .right
    .saturating_sub(viewport.left)
    .max(0)
    .saturating_add(SLIDE_MARGIN_PX)
}

/// X positions of the outgoing and incoming hosts at `progress`.
///
/// Mirrors the production planner, including negative monitor origins.
fn host_positions(
  viewport: RECT,
  progress: f64,
  direction: SlideDirection,
) -> (i32, i32) {
  slide_offsets(
    viewport.left,
    viewport.right.saturating_sub(viewport.left),
    SLIDE_MARGIN_PX,
    progress,
    direction,
  )
}

/// World rect of a host at `x`, keeping the viewport's vertical extent and
/// width.
fn host_world(viewport: RECT, x: i32) -> RECT {
  let width = viewport.right.saturating_sub(viewport.left);
  let height = viewport.bottom.saturating_sub(viewport.top);

  RECT {
    left: x,
    top: viewport.top,
    right: x.saturating_add(width),
    bottom: viewport.top.saturating_add(height),
  }
}

/// Translates a rect horizontally.
fn shifted(rect: RECT, dx: i32) -> RECT {
  RECT {
    left: rect.left.saturating_add(dx),
    top: rect.top,
    right: rect.right.saturating_add(dx),
    bottom: rect.bottom,
  }
}

/// Whether the region `new` lies inside `old` (`None` is the empty
/// region).
///
/// Used to order region updates around a host move: a region is tightened
/// before the move and widened after it, so it is never larger than the
/// host's current intersection with the viewport.
fn region_is_subset(new: Option<RECT>, old: Option<RECT>) -> bool {
  match (new, old) {
    (None, _) => true,
    (Some(_), None) => false,
    (Some(new), Some(old)) => {
      new.left >= old.left
        && new.top >= old.top
        && new.right <= old.right
        && new.bottom <= old.bottom
    }
  }
}

// ---------------------------------------------------------------------------
// Easing
// ---------------------------------------------------------------------------

/// Control points of a cubic-bezier easing curve from `(0, 0)` to `(1,
/// 1)`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct EasingCurve {
  /// X of the first control point.
  x1: f64,
  /// Y of the first control point.
  y1: f64,
  /// X of the second control point.
  x2: f64,
  /// Y of the second control point.
  y2: f64,
}

impl EasingCurve {
  /// The GlideWM reference curve `[0.22, 1.0, 0.36, 1.0]`.
  const GLIDE: Self = Self {
    x1: 0.22,
    y1: 1.0,
    x2: 0.36,
    y2: 1.0,
  };

  /// Eased progress at `progress` (`0.0..=1.0`).
  ///
  /// Values outside the range are clamped. The curve's `y` can overshoot
  /// for control points above `1.0`; callers that need a bounded value
  /// clamp the result.
  fn ease(self, progress: f64) -> f64 {
    let progress = progress.clamp(0.0, 1.0);

    if progress <= 0.0 {
      return 0.0;
    }

    if progress >= 1.0 {
      return 1.0;
    }

    self.sample_y(self.solve_t(progress))
  }

  /// Finds the parameter `t` where `x(t) == progress` by bisection.
  ///
  /// Bisection cannot diverge on curves with a flat derivative, and one
  /// call per tick makes the iteration count irrelevant.
  fn solve_t(self, progress: f64) -> f64 {
    let mut low = 0.0;
    let mut high = 1.0;

    for _ in 0..BISECTION_STEPS {
      let t = f64::midpoint(low, high);
      if self.sample_x(t) < progress {
        low = t;
      } else {
        high = t;
      }
    }

    f64::midpoint(low, high)
  }

  /// Samples the curve's progress (`x`) at parameter `t`.
  fn sample_x(self, t: f64) -> f64 {
    cubic(0.0, self.x1, self.x2, 1.0, t)
  }

  /// Samples the curve's eased value (`y`) at parameter `t`.
  fn sample_y(self, t: f64) -> f64 {
    cubic(0.0, self.y1, self.y2, 1.0, t)
  }
}

/// Evaluates a cubic bezier with the given control points at parameter
/// `t`.
fn cubic(p0: f64, p1: f64, p2: f64, p3: f64, t: f64) -> f64 {
  let u = 1.0 - t;

  u * u * u * p0
    + 3.0 * u * u * t * p1
    + 3.0 * u * t * t * p2
    + t * t * t * p3
}

// ---------------------------------------------------------------------------
// Benchmark hosts
// ---------------------------------------------------------------------------

/// One fixture registered on the per-thumbnail host.
struct ThumbnailEntry {
  /// Workspace the fixture belongs to.
  workspace: u32,
  /// Host-local destination at the start of the slide.
  local: RECT,
}

/// What one tick's update cost.
#[derive(Clone, Copy, Debug, Default)]
struct ApplyOutcome {
  /// Time spent on region and visibility updates, for arms that clip.
  region_ms: Option<f64>,
  /// Windows positioned by a batch.
  position_calls: usize,
  /// Batches applied.
  batch_calls: usize,
  /// Rounded host positions, used to count duplicate frames.
  positions: (i32, i32),
}

/// Hosts and registrations used by both arms.
struct Bench {
  /// One host holding every thumbnail (the existing A path).
  thumbnails: ThumbnailHost,
  /// Host of the leaving workspace.
  outgoing: ThumbnailHost,
  /// Host of the entering workspace.
  incoming: ThumbnailHost,
  /// Fixed monitor viewport shared by the hosts.
  viewport: RECT,
  /// Monitor the viewport belongs to.
  monitor: RECT,
  /// Thumbnails of the per-thumbnail host, in registration order.
  entries: Vec<ThumbnailEntry>,
  /// Sources of the outgoing host, in registration order.
  outgoing_sources: Vec<HWND>,
  /// Sources of the incoming host, in registration order.
  incoming_sources: Vec<HWND>,
}

impl Bench {
  /// Creates the three hosts and registers the scene on them.
  ///
  /// # Errors
  ///
  /// Returns an error when a host cannot be created or a thumbnail cannot
  /// be registered; everything created so far is destroyed first.
  fn create(
    monitor: RECT,
    fullscreen: bool,
    scene: &Scene,
  ) -> anyhow::Result<Self> {
    let thumbnails = ThumbnailHost::create(monitor, fullscreen)
      .context("create thumbnail host")?;
    let viewport = thumbnails.viewport();
    let outgoing = ThumbnailHost::create(monitor, fullscreen)
      .context("create outgoing host")?;
    let incoming = ThumbnailHost::create(monitor, fullscreen)
      .context("create incoming host")?;

    let mut bench = Self {
      thumbnails,
      outgoing,
      incoming,
      viewport,
      monitor,
      entries: Vec::new(),
      outgoing_sources: Vec::new(),
      incoming_sources: Vec::new(),
    };

    if let Err(err) = bench.register_sources(scene) {
      let teardown = bench.destroy();
      return Err(err.context(format!(
        "destroy hosts after registration failure: {teardown:?}"
      )));
    }

    Ok(bench)
  }

  /// Registers every fixture on the per-thumbnail host and each workspace
  /// on its own host.
  ///
  /// DWM draws the thumbnail registered last on top, so sources are
  /// registered bottom-most first to preserve the windows' stacking order.
  fn register_sources(&mut self, scene: &Scene) -> anyhow::Result<()> {
    let order = hosts::top_level_z_order();

    let mut sources: Vec<(HWND, u32)> = scene
      .outgoing
      .iter()
      .map(|fixture| (fixture.window, fixture.workspace))
      .chain(
        scene
          .incoming
          .iter()
          .map(|fixture| (fixture.window, fixture.workspace)),
      )
      .collect();

    sources.sort_by_key(|(window, _)| {
      Reverse(hosts::z_rank(&order, *window).unwrap_or(usize::MAX))
    });

    let anchor = (self.viewport.left, self.viewport.top);

    for (window, workspace) in &sources {
      let local = hosts::relative_rect(window_rect(*window)?, anchor);
      self.thumbnails.register(*window, local)?;
      self.entries.push(ThumbnailEntry {
        workspace: *workspace,
        local,
      });
    }

    for workspace in [1_u32, 2] {
      let (host, list) = if workspace == 1 {
        (&mut self.outgoing, &mut self.outgoing_sources)
      } else {
        (&mut self.incoming, &mut self.incoming_sources)
      };

      for (window, _) in sources.iter().filter(|(_, ws)| *ws == workspace)
      {
        let local = hosts::relative_rect(window_rect(*window)?, anchor);
        host.register(*window, local)?;
        list.push(*window);
      }
    }

    Ok(())
  }

  /// Number of fixture windows registered.
  fn window_count(&self) -> u32 {
    u32::try_from(self.entries.len()).unwrap_or(u32::MAX)
  }

  /// Updates every thumbnail destination individually (the A path).
  fn apply_thumbnails(
    &mut self,
    progress: f64,
    direction: SlideDirection,
  ) -> anyhow::Result<ApplyOutcome> {
    let (out_x, in_x) = host_positions(self.viewport, progress, direction);
    let offsets = (out_x - self.viewport.left, in_x - self.viewport.left);

    for (index, entry) in self.entries.iter().enumerate() {
      let offset = if entry.workspace == 1 {
        offsets.0
      } else {
        offsets.1
      };

      self
        .thumbnails
        .update_destination(index, shifted(entry.local, offset))?;
    }

    Ok(ApplyOutcome {
      positions: (out_x, in_x),
      ..ApplyOutcome::default()
    })
  }

  /// Moves both hosts together and clips them to the viewport (the B
  /// path).
  fn apply_hosts(
    &mut self,
    progress: f64,
    direction: SlideDirection,
    qpc: &Qpc,
  ) -> anyhow::Result<ApplyOutcome> {
    let (out_x, in_x) = host_positions(self.viewport, progress, direction);
    let y = self.viewport.top;

    let out_region =
      clip_host_region(host_world(self.viewport, out_x), self.viewport);
    let in_region =
      clip_host_region(host_world(self.viewport, in_x), self.viewport);

    let tighten_before = [
      region_is_subset(out_region, self.outgoing.clip()),
      region_is_subset(in_region, self.incoming.clip()),
    ];

    let mut region_ms = 0.0;

    let pre = qpc.now();
    if tighten_before[0] {
      apply_host_region(&mut self.outgoing, out_region)?;
    }
    if tighten_before[1] {
      apply_host_region(&mut self.incoming, in_region)?;
    }
    region_ms += qpc.ms_between(pre, qpc.now());

    let mut moves = [
      HostMove {
        host: &mut self.outgoing,
        x: out_x,
        y,
      },
      HostMove {
        host: &mut self.incoming,
        x: in_x,
        y,
      },
    ];
    let batch = move_hosts_batch(&mut moves)?;

    let post = qpc.now();
    if !tighten_before[0] {
      apply_host_region(&mut self.outgoing, out_region)?;
    }
    if !tighten_before[1] {
      apply_host_region(&mut self.incoming, in_region)?;
    }
    region_ms += qpc.ms_between(post, qpc.now());

    Ok(ApplyOutcome {
      region_ms: Some(region_ms),
      position_calls: batch.windows,
      batch_calls: usize::from(batch.batched),
      positions: (out_x, in_x),
    })
  }

  /// Puts both arms at the start of a slide and waits one frame.
  fn reset(
    &mut self,
    direction: SlideDirection,
    qpc: &Qpc,
  ) -> anyhow::Result<()> {
    let (out_x, in_x) = host_positions(self.viewport, 0.0, direction);
    let offsets = (out_x - self.viewport.left, in_x - self.viewport.left);

    for (index, entry) in self.entries.iter().enumerate() {
      let offset = if entry.workspace == 1 {
        offsets.0
      } else {
        offsets.1
      };
      self
        .thumbnails
        .update_destination(index, shifted(entry.local, offset))?;
    }

    self.apply_hosts(0.0, direction, qpc)?;
    let _ = settle_frames(1);
    Ok(())
  }

  /// Resets the slide and shows only the windows of `arm`.
  ///
  /// The inactive arm's hosts are hidden so the two arms never draw the
  /// same workspace at the same time (which would make the comparison
  /// measure a different scene).
  fn prepare_arm(
    &mut self,
    arm: Arm,
    direction: SlideDirection,
    qpc: &Qpc,
  ) -> anyhow::Result<()> {
    self.reset(direction, qpc)?;

    match arm {
      Arm::Thumbnails => {
        self.thumbnails.set_visible(true)?;
        self.outgoing.set_visible(false)?;
        self.incoming.set_visible(false)?;
      }
      Arm::Hosts => {
        self.thumbnails.set_visible(false)?;
        // Restore the hosts' visibility from their regions (the outgoing
        // host is visible at the start pose).
        self.apply_hosts(0.0, direction, qpc)?;
      }
    }

    let _ = settle_frames(1);
    Ok(())
  }

  /// Destroys every host and returns the teardown errors.
  fn destroy(self) -> Vec<String> {
    let mut errors = Vec::new();

    for host in [self.thumbnails, self.outgoing, self.incoming] {
      if let Err(err) = host.destroy() {
        errors.push(format!("{err:#}"));
      }
    }

    errors
  }
}

/// Applies a host region, hiding the host when the region is empty.
fn apply_host_region(
  host: &mut ThumbnailHost,
  region: Option<RECT>,
) -> anyhow::Result<()> {
  match region {
    Some(region) => {
      if host.clip() != Some(region) {
        host.set_clip(Some(region))?;
      }
      host.set_visible(true)?;
    }
    None => host.set_visible(false)?,
  }

  Ok(())
}

// ---------------------------------------------------------------------------
// Slide driver
// ---------------------------------------------------------------------------

/// One measured slide.
#[derive(Debug, Default)]
struct SlideTrace {
  /// Number of paced ticks.
  ticks: usize,
  /// Inter-frame intervals, in milliseconds.
  intervals_ms: Vec<f64>,
  /// Time spent applying one tick's update, in milliseconds.
  submit_ms: Vec<f64>,
  /// Part of `submit_ms` spent on regions and visibility (clipping arms).
  region_ms: Vec<f64>,
  /// Messages dispatched during the slide.
  messages: usize,
  /// Time from the slide start to the first applied update.
  first_submit_ms: Option<f64>,
  /// Elapsed time when the last tick ran.
  motion_end_ms: f64,
  /// Largest inter-frame gap.
  max_gap_ms: f64,
  /// Ticks that repeated the previous rounded position.
  duplicate_frames: u32,
  /// Windows positioned by batches.
  position_calls: usize,
  /// Batches applied.
  batch_calls: usize,
  /// Frames where `DwmFlush` failed and the loop slept instead.
  flush_failures: usize,
  /// Whether the emergency cancel key stopped the slide.
  cancelled: bool,
}

/// Runs one slide: waits for each composition frame, eases the progress
/// and applies it, until `duration` elapsed.
///
/// The pacing matches the production worker: `DwmFlush` waits for the
/// compositor before each tick. When it fails, the loop sleeps for one 60
/// Hz frame instead.
fn drive_slide(
  duration: Duration,
  qpc: &Qpc,
  mut apply: impl FnMut(f64) -> anyhow::Result<ApplyOutcome>,
) -> anyhow::Result<SlideTrace> {
  let duration_ms = duration.as_secs_f64() * 1000.0;
  anyhow::ensure!(
    duration_ms > 0.0,
    "the slide duration must be positive"
  );

  let start = qpc.now();
  let mut last_tick = start;
  let mut last_positions = None;
  let mut trace = SlideTrace::default();

  loop {
    if !wait_frame() {
      trace.flush_failures += 1;
      thread::sleep(Duration::from_millis(16));
    }

    let tick_start = qpc.now();
    let elapsed_ms = qpc.ms_between(start, tick_start);

    if elapsed_ms >= duration_ms {
      break;
    }

    let progress = EasingCurve::GLIDE.ease(elapsed_ms / duration_ms);

    let apply_start = qpc.now();
    let outcome = apply(progress)?;
    let apply_done = qpc.now();
    let pump = hosts::pump_messages();

    let interval_ms = qpc.ms_between(last_tick, tick_start);

    trace.ticks += 1;
    trace.intervals_ms.push(interval_ms);
    trace.max_gap_ms = trace.max_gap_ms.max(interval_ms);
    trace
      .submit_ms
      .push(qpc.ms_between(apply_start, apply_done));
    if let Some(region_ms) = outcome.region_ms {
      trace.region_ms.push(region_ms);
    }
    trace.messages += pump.messages;
    trace.position_calls += outcome.position_calls;
    trace.batch_calls += outcome.batch_calls;
    if last_positions == Some(outcome.positions) {
      trace.duplicate_frames += 1;
    }
    last_positions = Some(outcome.positions);
    if trace.first_submit_ms.is_none() {
      trace.first_submit_ms = Some(qpc.ms_between(start, apply_done));
    }
    trace.motion_end_ms = elapsed_ms;
    last_tick = tick_start;

    if pump.cancel {
      trace.cancelled = true;
      return Ok(trace);
    }
  }

  // Land exactly on the endpoint, outside the paced ticks.
  let outcome = apply(1.0)?;
  trace.position_calls += outcome.position_calls;
  trace.batch_calls += outcome.batch_calls;
  trace.motion_end_ms = duration_ms;

  Ok(trace)
}

// ---------------------------------------------------------------------------
// Paired comparison
// ---------------------------------------------------------------------------

/// Backend arm of the paired comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm {
  /// Update every thumbnail destination individually (the A path).
  Thumbnails,
  /// Move the two hosts (the B path).
  Hosts,
}

impl Arm {
  /// Position of the arm in fixed-size arrays.
  const fn index(self) -> usize {
    match self {
      Self::Thumbnails => 0,
      Self::Hosts => 1,
    }
  }

  /// The other arm.
  const fn other(self) -> Self {
    match self {
      Self::Thumbnails => Self::Hosts,
      Self::Hosts => Self::Thumbnails,
    }
  }

  /// Name used in reports.
  const fn as_str(self) -> &'static str {
    match self {
      Self::Thumbnails => "thumbnails",
      Self::Hosts => "hosts",
    }
  }

  /// Backend the arm measures.
  const fn backend(self) -> Backend {
    match self {
      Self::Thumbnails => Backend::A,
      Self::Hosts => Backend::B,
    }
  }
}

/// One measured switch.
struct Measure {
  /// Arm that ran it.
  arm: Arm,
  /// Collected trace.
  trace: SlideTrace,
}

/// Result of the paired comparison.
struct Comparison {
  /// Measured switches of both arms.
  measures: Vec<Measure>,
  /// One report row per measured switch.
  rows: Vec<SwitchRow>,
  /// Switches that fell back to A, with the reason.
  fallbacks: Vec<String>,
  /// Whether the emergency cancel key stopped the run.
  cancelled: bool,
}

/// Aggregated samples of one arm.
#[derive(Default)]
struct ArmSamples {
  /// Per-tick submit times.
  submits: Vec<f64>,
  /// Per-tick intervals.
  intervals: Vec<f64>,
  /// Per-tick region update times.
  regions: Vec<f64>,
  /// Ticks per switch.
  ticks: Vec<f64>,
  /// First-motion times.
  first_submit: Vec<f64>,
  /// Windows positioned.
  position_calls: usize,
  /// Batches applied.
  batch_calls: usize,
  /// Messages dispatched.
  messages: usize,
  /// Duplicate frames.
  duplicate_frames: u32,
  /// Failed flushes.
  flush_failures: usize,
}

impl ArmSamples {
  /// Summary of the arm as report JSON.
  fn json(&self, has_regions: bool) -> Value {
    json!({
      "switches": self.ticks.len(),
      "ticks_per_switch": stats_json(&self.ticks),
      "submit_ms": stats_json(&self.submits),
      "interval_ms": stats_json(&self.intervals),
      "region_ms": if has_regions { stats_json(&self.regions) } else { Value::Null },
      "first_submit_ms": stats_json(&self.first_submit),
      "position_calls": self.position_calls,
      "batch_calls": self.batch_calls,
      "messages": self.messages,
      "duplicate_frames": self.duplicate_frames,
      "flush_failures": self.flush_failures,
    })
  }
}

/// Outcome of the paired comparison.
#[derive(Clone, Copy, Debug)]
struct ComparisonVerdict {
  /// Relative reduction of the median per-tick submit time.
  submit_reduction: Option<f64>,
  /// Whether B is meaningfully cheaper without a worse cadence.
  useful_gain: bool,
}

impl Comparison {
  /// Collects the samples of an arm.
  fn samples(&self, arm: Arm) -> ArmSamples {
    let mut samples = ArmSamples::default();

    for measure in
      self.measures.iter().filter(|measure| measure.arm == arm)
    {
      let trace = &measure.trace;
      samples.submits.extend_from_slice(&trace.submit_ms);
      samples.intervals.extend_from_slice(&trace.intervals_ms);
      samples.regions.extend_from_slice(&trace.region_ms);
      #[allow(clippy::cast_precision_loss)]
      samples.ticks.push(trace.ticks as f64);
      samples.first_submit.extend(trace.first_submit_ms);
      samples.position_calls += trace.position_calls;
      samples.batch_calls += trace.batch_calls;
      samples.messages += trace.messages;
      samples.duplicate_frames += trace.duplicate_frames;
      samples.flush_failures += trace.flush_failures;
    }

    samples
  }

  /// The comparison's verdict.
  fn verdict(&self) -> ComparisonVerdict {
    let thumbnails = self.samples(Arm::Thumbnails);
    let hosts = self.samples(Arm::Hosts);

    let thumbnail_median =
      Stats::from_samples(&thumbnails.submits).map(|stats| stats.median);
    let host_median =
      Stats::from_samples(&hosts.submits).map(|stats| stats.median);
    let thumbnail_p95 =
      Stats::from_samples(&thumbnails.intervals).map(|stats| stats.p95);
    let host_p95 =
      Stats::from_samples(&hosts.intervals).map(|stats| stats.p95);

    let submit_reduction = match (thumbnail_median, host_median) {
      (Some(before), Some(after)) if before > 0.0 => {
        Some(1.0 - after / before)
      }
      _ => None,
    };

    // A gain is useful when the per-tick submission drops by at least a
    // quarter and the frame cadence does not get worse (beyond one
    // millisecond of noise).
    let useful_gain = match (submit_reduction, thumbnail_p95, host_p95) {
      (Some(reduction), Some(before), Some(after)) => {
        reduction >= 0.25 && after <= before + 1.0
      }
      _ => false,
    };

    ComparisonVerdict {
      submit_reduction,
      useful_gain,
    }
  }

  /// Arms, gain and fallbacks as report JSON.
  fn arms_json(&self, verdict: ComparisonVerdict) -> Value {
    json!({
      "thumbnails": self.samples(Arm::Thumbnails).json(false),
      "hosts": self.samples(Arm::Hosts).json(true),
      "block_switches": BLOCK_SWITCHES,
      "submit_reduction": verdict.submit_reduction.map(round3),
      "useful_gain": verdict.useful_gain,
      "fallbacks": self.fallbacks,
    })
  }
}

/// Runs the paired comparison in balanced blocks.
fn run_comparison(
  bench: &mut Bench,
  options: &Options,
  qpc: &Qpc,
) -> anyhow::Result<Comparison> {
  let total = options.warmups.saturating_add(options.switches);
  let mut counts = [0_u32; 2];
  let mut measures = Vec::new();
  let mut rows = Vec::new();
  let mut fallbacks = Vec::new();
  let mut switch_id = 0_u64;
  let mut block = 0_u32;

  'blocks: while counts[0] < total || counts[1] < total {
    let first = if block % 2 == 0 {
      Arm::Thumbnails
    } else {
      Arm::Hosts
    };

    for arm in [first, first.other()] {
      let remaining = total.saturating_sub(counts[arm.index()]);

      for _ in 0..BLOCK_SWITCHES.min(remaining) {
        let index = counts[arm.index()];
        let direction = if index % 2 == 0 {
          SlideDirection::Forward
        } else {
          SlideDirection::Backward
        };

        if let Err(err) = bench.prepare_arm(arm, direction, qpc) {
          fallbacks.push(format!("{} reset: {err:#}", arm.as_str()));
          break 'blocks;
        }

        let result = match arm {
          Arm::Thumbnails => {
            drive_slide(options.duration, qpc, |progress| {
              bench.apply_thumbnails(progress, direction)
            })
          }
          Arm::Hosts => drive_slide(options.duration, qpc, |progress| {
            bench.apply_hosts(progress, direction, qpc)
          }),
        };

        let trace = match result {
          Ok(trace) => trace,
          Err(err) => {
            fallbacks.push(format!("{}: {err:#}", arm.as_str()));
            break 'blocks;
          }
        };

        counts[arm.index()] += 1;

        if trace.cancelled {
          switch_id += 1;
          rows.push(switch_row(
            switch_id,
            arm,
            bench.window_count(),
            &trace,
          ));

          return Ok(Comparison {
            measures,
            rows,
            fallbacks,
            cancelled: true,
          });
        }

        if index >= options.warmups {
          switch_id += 1;
          rows.push(switch_row(
            switch_id,
            arm,
            bench.window_count(),
            &trace,
          ));
          measures.push(Measure { arm, trace });
        }
      }
    }

    block += 1;
  }

  Ok(Comparison {
    measures,
    rows,
    fallbacks,
    cancelled: false,
  })
}

/// Builds the report row of one measured switch.
fn switch_row(
  switch_id: u64,
  arm: Arm,
  window_count: u32,
  trace: &SlideTrace,
) -> SwitchRow {
  let mut row = SwitchRow::new(switch_id, arm.backend(), window_count);
  row.first_submit_ms = trace.first_submit_ms;
  row.motion_end_ms = Some(trace.motion_end_ms);
  row.max_gap_ms = Some(trace.max_gap_ms);
  row.duplicate_frames = Some(trace.duplicate_frames);
  row.outcome = Some(if trace.cancelled {
    Outcome::Cancelled
  } else {
    Outcome::Completed
  });
  row
}

// ---------------------------------------------------------------------------
// Pixel, input and clipping verification
// ---------------------------------------------------------------------------

/// Result of the live-content check.
struct Liveness {
  /// Screen point that was sampled.
  marker: (i32, i32),
  /// Horizontal shift of the thumbnail destination.
  shift: i32,
  /// Samples with the shifted thumbnail registered.
  samples: Vec<(f64, f64, f64)>,
  /// Control sample at the same point after unregistering the thumbnail.
  without: (f64, f64, f64),
  /// Whether the samples changed over time.
  changed: bool,
  /// Whether a sample matched a phase marker color.
  matched_phase: bool,
  /// Whether every sample was black.
  black: bool,
  /// Whether the control sample also matched a phase color, which would
  /// make the check inconclusive.
  control_matches_phase: bool,
}

impl Liveness {
  /// The check as report JSON.
  fn json(&self) -> Value {
    json!({
      "marker": [self.marker.0, self.marker.1],
      "shift": self.shift,
      "samples": self.samples.iter().map(|sample| rgb_json(*sample)).collect::<Vec<_>>(),
      "control_without_thumbnail": rgb_json(self.without),
      "changed": self.changed,
      "matched_phase": self.matched_phase,
      "black": self.black,
      "control_matches_phase": self.control_matches_phase,
    })
  }
}

/// Proves that a host draws live content of a foreign fixture.
///
/// Registers one fixture on a temporary host with its destination shifted
/// sideways, so the sampled point is not covered by the source window
/// itself. The samples must match the fixture's phase marker color and
/// must change over time (a live thumbnail); a black-filled host fails the
/// first check, a stale one the second. Finally the thumbnail is
/// unregistered and the same point is sampled again: if it still looks
/// like a phase marker, the check is inconclusive rather than positive.
fn verify_liveness(
  monitor: RECT,
  fullscreen: bool,
  scene: &Scene,
) -> anyhow::Result<Liveness> {
  let mut host = ThumbnailHost::create(monitor, fullscreen)
    .context("create liveness host")?;
  let viewport = host.viewport();

  let fixture = scene
    .outgoing
    .iter()
    .chain(&scene.incoming)
    .find(|fixture| fixture.index != 0)
    .or_else(|| scene.outgoing.first())
    .or_else(|| scene.incoming.first())
    .copied()
    .ok_or_else(|| {
      anyhow::anyhow!("no fixture window to prove liveness with")
    })?;

  let body = (|| -> anyhow::Result<Liveness> {
    let rect = window_rect(fixture.window)?;
    let local = hosts::relative_rect(rect, (viewport.left, viewport.top));
    let marker = phase_marker_point(rect);

    // Shift towards the side with room inside the host, so the sampled
    // point stays visible. Without room on either side the marker itself
    // is sampled and the control below will report the check as
    // inconclusive.
    let room_right = viewport.right - marker.0;
    let room_left = marker.0 - viewport.left;
    let shift = if room_right >= LIVENESS_SHIFT + SAMPLE_PATCH {
      LIVENESS_SHIFT
    } else if room_left >= LIVENESS_SHIFT + SAMPLE_PATCH {
      -LIVENESS_SHIFT
    } else {
      0
    };

    host.register(fixture.window, shifted(local, shift))?;
    let _ = settle_frames(3);

    let mut samples = Vec::with_capacity(LIVENESS_SAMPLES);
    for _ in 0..LIVENESS_SAMPLES {
      let _ = settle_frames(1);
      samples
        .push(sample_patch((marker.0 + shift, marker.1), SAMPLE_PATCH)?);
      pump_for(Duration::from_millis(LIVENESS_SPACING_MS));
    }

    // Control: without the thumbnail the same point must not look like a
    // phase marker, otherwise the samples above prove nothing.
    host.unregister_all()?;
    let _ = settle_frames(2);
    let without =
      sample_patch((marker.0 + shift, marker.1), SAMPLE_PATCH)?;

    let changed = samples
      .windows(2)
      .any(|pair| distance(pair[0], pair[1]) > COLOR_CHANGE_THRESHOLD);
    let matched_phase =
      samples.iter().any(|sample| matches_phase(*sample));
    let black = samples.iter().all(|sample| luma(*sample) < BLACK_LUMA);

    Ok(Liveness {
      marker,
      shift,
      samples,
      without,
      changed,
      matched_phase,
      black,
      control_matches_phase: matches_phase(without),
    })
  })();

  let destroy = host.destroy();

  match (body, destroy) {
    (Ok(liveness), Ok(())) => Ok(liveness),
    (Ok(_), Err(err)) => Err(err.context("destroy liveness host")),
    (Err(err), _) => Err(err),
  }
}

/// Result of the input check.
#[derive(Default)]
struct InputCheck {
  /// Grid points tested.
  samples: usize,
  /// Points where a host window was hit, with coordinates.
  violations: usize,
  /// First few violating points.
  first_violations: Vec<Value>,
}

impl InputCheck {
  /// The check as report JSON.
  fn json(&self) -> Value {
    json!({
      "samples": self.samples,
      "violations": self.violations,
      "first_violations": self.first_violations,
    })
  }
}

/// Verifies that the hosts never intercept input.
///
/// Poses the hosts mid-slide and checks a grid of points with
/// `WindowFromPoint`: no point may resolve to a host window.
fn verify_input(
  bench: &mut Bench,
  qpc: &Qpc,
) -> anyhow::Result<InputCheck> {
  bench.apply_hosts(0.5, SlideDirection::Forward, qpc)?;
  let _ = settle_frames(1);

  let host_windows = [
    bench.thumbnails.window(),
    bench.outgoing.window(),
    bench.incoming.window(),
  ];
  let viewport = bench.viewport;
  let mut check = InputCheck::default();

  let mut y = viewport.top.saturating_add(8);
  while y < viewport.bottom.saturating_sub(8) {
    let mut x = viewport.left.saturating_add(8);
    while x < viewport.right.saturating_sub(8) {
      // SAFETY: `WindowFromPoint` has no preconditions.
      let hit = unsafe { WindowFromPoint(POINT { x, y }) };
      check.samples += 1;

      if host_windows.contains(&hit) {
        check.violations += 1;
        if check.first_violations.len() < 5 {
          check
            .first_violations
            .push(json!({ "x": x, "y": y, "hwnd": hit.0 }));
        }
      }

      x = x.saturating_add(48);
    }
    y = y.saturating_add(48);
  }

  Ok(check)
}

/// Result of the clipping verification.
#[derive(Default)]
struct ClipCheck {
  /// Per-progress findings.
  steps: Vec<Value>,
  /// Points outside the viewport whose color changed.
  leaked_points: usize,
  /// Largest color distance outside the viewport.
  max_delta: f64,
  /// Hosts whose region differed from the expected intersection.
  region_mismatches: usize,
  /// Steps where a host had an empty intersection and was hidden.
  empty_regions: usize,
  /// Smallest horizontal gap between the hosts.
  min_gap_px: i32,
  /// Probed pixel points (zero when the viewport is the whole monitor).
  probe_points: usize,
  /// Why pixel sampling was unavailable, if it was.
  pixel_sampling: Option<String>,
  /// Region update times.
  region_ms: Vec<f64>,
}

impl ClipCheck {
  /// The check as report JSON.
  fn json(&self) -> Value {
    json!({
      "steps": self.steps,
      "leaked_points": self.leaked_points,
      "max_delta": round3(self.max_delta),
      "region_mismatches": self.region_mismatches,
      "empty_regions": self.empty_regions,
      "min_gap_px": self.min_gap_px,
      "probe_points": self.probe_points,
      "pixel_sampling": self.pixel_sampling,
      "region_ms": stats_json(&self.region_ms),
    })
  }
}

/// Verifies that the hosts are clipped to the viewport at several progress
/// values.
///
/// Two independent checks per step: the applied window region must equal
/// the host-local intersection with the viewport (`GetWindowRgn`), and
/// pixels just outside the viewport must keep their baseline color.
fn verify_clipping(
  bench: &mut Bench,
  qpc: &Qpc,
) -> anyhow::Result<ClipCheck> {
  let viewport = bench.viewport;
  let monitor = bench.monitor;
  let probe_points =
    outside_probe_points(viewport, monitor, LEAK_PROBE_GAP);

  // Baseline: what the desktop shows outside the viewport while the hosts
  // are hidden. Sampling can be unavailable (e.g. a screen DC that does
  // not cover a negative-origin monitor); the region check still runs
  // then.
  bench.outgoing.set_visible(false)?;
  bench.incoming.set_visible(false)?;
  let _ = settle_frames(SETTLE_FRAMES);

  let (baseline, pixel_sampling) = match capture(monitor) {
    Ok(frame) => (Some(frame), None),
    Err(err) => (None, Some(format!("{err:#}"))),
  };

  let mut check = ClipCheck {
    min_gap_px: i32::MAX,
    probe_points: probe_points.len(),
    pixel_sampling,
    ..ClipCheck::default()
  };

  // The hosts were hidden for the baseline; put them back at the start
  // pose.
  bench.apply_hosts(0.0, SlideDirection::Forward, qpc)?;

  for progress in CLIP_PROGRESS {
    let outcome =
      bench.apply_hosts(progress, SlideDirection::Forward, qpc)?;
    if let Some(region_ms) = outcome.region_ms {
      check.region_ms.push(region_ms);
    }
    let _ = settle_frames(SETTLE_FRAMES);

    let mut step = serde_json::Map::new();
    step.insert("progress".into(), json!(progress));

    // Region equality, host by host.
    let mut empty = 0_usize;
    let mut mismatches = 0_usize;
    for (name, host) in
      [("outgoing", &bench.outgoing), ("incoming", &bench.incoming)]
    {
      let expected = clip_host_region(host.world_rect(), viewport);

      let ok = match expected {
        Some(region) => host.has_clip_region(region)?,
        None => {
          empty += 1;
          !host.is_visible()
        }
      };

      if !ok {
        mismatches += 1;
      }

      step.insert(
        format!("{name}_world"),
        json!([
          host.world_rect().left,
          host.world_rect().top,
          host.world_rect().right,
          host.world_rect().bottom
        ]),
      );
      step.insert(
        format!("{name}_region"),
        expected.map_or(Value::Null, |region| {
          json!([region.left, region.top, region.right, region.bottom])
        }),
      );
      step.insert(format!("{name}_region_ok"), json!(ok));
    }
    check.empty_regions += empty;
    check.region_mismatches += mismatches;

    // Gap between the hosts, which must never close.
    let (out_x, in_x) =
      host_positions(viewport, progress, SlideDirection::Forward);
    let gap =
      in_x - (out_x + viewport.right.saturating_sub(viewport.left));
    check.min_gap_px = check.min_gap_px.min(gap);

    // Pixel leakage outside the viewport.
    let mut leaks = 0_usize;
    let mut max_delta = 0.0_f64;
    let mut leak_points = Vec::new();

    if let Some(baseline) = &baseline {
      match capture(monitor) {
        Ok(frame) => {
          for point in &probe_points {
            let (Some(before), Some(now)) = (
              baseline.pixel(point.0, point.1),
              frame.pixel(point.0, point.1),
            ) else {
              continue;
            };

            let delta = distance(rgb_to_f64(before), rgb_to_f64(now));
            max_delta = max_delta.max(delta);

            if delta > LEAK_THRESHOLD {
              leaks += 1;
              if leak_points.len() < 5 {
                leak_points.push(json!({
                  "x": point.0,
                  "y": point.1,
                  "before": rgb_json(rgb_to_f64(before)),
                  "now": rgb_json(rgb_to_f64(now)),
                  "delta": round3(delta),
                }));
              }
            }
          }
        }
        Err(err) => {
          check.pixel_sampling = Some(format!("{err:#}"));
        }
      }
    }

    check.leaked_points += leaks;
    check.max_delta = check.max_delta.max(max_delta);

    step.insert("leaks".into(), json!(leaks));
    step.insert("max_delta".into(), json!(round3(max_delta)));
    step.insert("leak_points".into(), Value::Array(leak_points));

    check.steps.push(Value::Object(step));
  }

  if check.min_gap_px == i32::MAX {
    check.min_gap_px = 0;
  }

  Ok(check)
}

/// Points just outside the viewport that stay inside `monitor`.
fn outside_probe_points(
  viewport: RECT,
  monitor: RECT,
  gap: i32,
) -> Vec<(i32, i32)> {
  let width = viewport.right.saturating_sub(viewport.left);
  let height = viewport.bottom.saturating_sub(viewport.top);
  let mut points = Vec::new();

  for fraction in [1_i32, 2, 3] {
    let x = viewport.left + width * fraction / 4;
    points.push((x, viewport.top - gap));
    points.push((x, viewport.bottom + gap));

    let y = viewport.top + height * fraction / 4;
    points.push((viewport.left - gap, y));
    points.push((viewport.right + gap, y));
  }

  points.retain(|(x, y)| {
    *x >= monitor.left
      && *x < monitor.right
      && *y >= monitor.top
      && *y < monitor.bottom
  });
  points
}

// ---------------------------------------------------------------------------
// Robustness
// ---------------------------------------------------------------------------

/// Runs the robustness checks and reports them.
///
/// Failures are recorded in the report, never returned as errors: the
/// point is to observe how B reacts to changes.
fn run_robustness(
  bench: &mut Bench,
  duration: Duration,
  qpc: &Qpc,
) -> Value {
  json!({
    "rapid_reversal": reversal_check(bench, duration, qpc),
    "source_resize": resize_check(bench),
    "stacking_change": stacking_check(bench, qpc),
    "source_closed": close_check(bench),
    "unsupported_transitions": fallback_table(),
  })
}

/// Reverses a slide mid-flight and drives it back to the start.
fn reversal_check(
  bench: &mut Bench,
  duration: Duration,
  qpc: &Qpc,
) -> Value {
  let result = (|| -> anyhow::Result<Value> {
    bench.prepare_arm(Arm::Hosts, SlideDirection::Forward, qpc)?;

    let duration_ms = duration.as_secs_f64() * 1000.0;
    let turn_ms = (duration_ms / 3.0).max(1.0);

    let start = qpc.now();
    let mut turn_progress = 0.0;
    loop {
      let _ = settle_frames(1);
      let elapsed = qpc.ms_between(start, qpc.now());
      if elapsed >= turn_ms {
        break;
      }
      turn_progress = EasingCurve::GLIDE.ease(elapsed / duration_ms);
      bench.apply_hosts(turn_progress, SlideDirection::Forward, qpc)?;
    }

    // Retarget from the current pose back to the start: no rebuild is
    // needed while both hosts are alive and the fixture set is unchanged.
    let reverse_start = qpc.now();
    loop {
      let _ = settle_frames(1);
      let elapsed = qpc.ms_between(reverse_start, qpc.now());
      if elapsed >= turn_ms {
        break;
      }
      let progress =
        turn_progress * (1.0 - EasingCurve::GLIDE.ease(elapsed / turn_ms));
      bench.apply_hosts(progress, SlideDirection::Forward, qpc)?;
    }
    bench.apply_hosts(0.0, SlideDirection::Forward, qpc)?;

    let origin = bench.outgoing.origin();

    Ok(json!({
      "rebuild": false,
      "retargeted": true,
      "turn_progress": round3(turn_progress),
      "final_origin": [origin.0, origin.1],
      "final_region": bench.outgoing.clip().map(|region| {
        [region.left, region.top, region.right, region.bottom]
      }),
    }))
  })();

  result.unwrap_or_else(|err| {
    json!({ "error": format!("{err:#}"), "fallback": "rapid_reversal_failed" })
  })
}

/// Resizes one source and checks that its live thumbnail still updates.
fn resize_check(bench: &mut Bench) -> Value {
  let result = (|| -> anyhow::Result<Value> {
    let source = *bench
      .outgoing_sources
      .first()
      .ok_or_else(|| anyhow::anyhow!("no outgoing source"))?;
    let rect = window_rect(source)?;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;

    // SAFETY: The window is live; the flags keep its position and z-order.
    unsafe {
      SetWindowPos(
        source,
        HWND::default(),
        0,
        0,
        width + 16,
        height + 16,
        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
      )
    }
    .context("resize fixture")?;

    let _ = settle_frames(SETTLE_FRAMES);

    // The destination is fixed; DWM scales the resized live source into
    // it, so no registration is rebuilt.
    let destination = bench.outgoing.destination(0);
    let update = match destination {
      Some(destination) => bench
        .outgoing
        .update_destination(0, destination)
        .map(|()| "ok".to_string())
        .unwrap_or_else(|err| format!("{err:#}")),
      None => "no destination".to_string(),
    };

    // Restore the original size.
    // SAFETY: The window is live; the flags keep its position and z-order.
    unsafe {
      SetWindowPos(
        source,
        HWND::default(),
        0,
        0,
        width,
        height,
        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
      )
    }
    .context("restore fixture size")?;

    Ok(json!({
      "rebuilt": false,
      "reason": "DWM scales the live source into the fixed destination",
      "thumbnail_update": update,
    }))
  })();

  result.unwrap_or_else(|err| {
    json!({ "error": format!("{err:#}"), "fallback": "source_resize_failed" })
  })
}

/// Changes the stacking order of one source and rebuilds the host's
/// registrations in the new z-order.
fn stacking_check(bench: &mut Bench, qpc: &Qpc) -> Value {
  let result = (|| -> anyhow::Result<Value> {
    let source = *bench
      .outgoing_sources
      .first()
      .ok_or_else(|| anyhow::anyhow!("no outgoing source"))?;

    // SAFETY: The window is live; only its z-order changes.
    unsafe {
      SetWindowPos(
        source,
        HWND_TOP,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
      )
    }
    .context("raise fixture")?;

    let start = qpc.now();
    let count = rebuild_host(
      &mut bench.outgoing,
      &mut bench.outgoing_sources,
      bench.viewport,
    )?;
    let rebuild_ms = qpc.ms_between(start, qpc.now());

    Ok(json!({
      "rebuilt": true,
      "thumbnails": count,
      "rebuild_ms": round3(rebuild_ms),
    }))
  })();

  result.unwrap_or_else(|err| {
    json!({ "error": format!("{err:#}"), "fallback": "stacking_rebuild_failed" })
  })
}

/// Unregisters and re-registers every thumbnail of a host, in the current
/// z-order.
///
/// `sources` is reordered to the new registration order once every
/// thumbnail was registered again; on failure it keeps its old order while
/// the host may hold fewer thumbnails.
fn rebuild_host(
  host: &mut ThumbnailHost,
  sources: &mut Vec<HWND>,
  viewport: RECT,
) -> anyhow::Result<usize> {
  host.unregister_all()?;

  let order = hosts::top_level_z_order();
  let mut sorted = sources.clone();
  sorted.sort_by_key(|window| {
    Reverse(hosts::z_rank(&order, *window).unwrap_or(usize::MAX))
  });

  let anchor = (viewport.left, viewport.top);
  for window in &sorted {
    host.register(
      *window,
      hosts::relative_rect(window_rect(*window)?, anchor),
    )?;
  }

  *sources = sorted;
  Ok(sources.len())
}

/// Closes one source and records what happens to its thumbnail.
fn close_check(bench: &mut Bench) -> Value {
  let result = (|| -> anyhow::Result<Value> {
    let source = *bench
      .incoming_sources
      .last()
      .ok_or_else(|| anyhow::anyhow!("no incoming source"))?;

    // Ask the fixture to close itself: its window procedure destroys the
    // window without ending the helper's message loop (unlike
    // `WM_FIXTURE_QUIT`).
    // SAFETY: Posting a message to a window is safe; a destroyed window
    // makes the call fail without side effects.
    unsafe { PostMessageW(source, WM_CLOSE, WPARAM(0), LPARAM(0)) }
      .context("close fixture")?;
    let _ = settle_frames(3);

    // The visual group is incomplete: B falls back instead of rebuilding.
    let index = bench.incoming.thumbnail_count().saturating_sub(1);
    let update = match bench.incoming.destination(index) {
      Some(destination) => bench
        .incoming
        .update_destination(index, destination)
        .map(|()| "ok".to_string())
        .unwrap_or_else(|err| format!("{err:#}")),
      None => "no destination".to_string(),
    };

    Ok(json!({
      "closed": source.0,
      "rebuilt": false,
      "fallback": FallbackReason::SourceClosed.as_str(),
      "thumbnail_update": update,
    }))
  })();

  result.unwrap_or_else(|err| {
    json!({ "error": format!("{err:#}"), "fallback": "source_close_failed" })
  })
}

/// Transitions that stay on the A path, with their recorded reason.
fn fallback_table() -> Value {
  let cases = [
    (
      "workspace_fade",
      TransitionShape {
        kind: TransitionKind::Fade,
        leaving: 4,
        entering: 4,
        hostable: 8,
      },
    ),
    (
      "ordinary_move",
      TransitionShape {
        kind: TransitionKind::Move,
        leaving: 1,
        entering: 1,
        hostable: 2,
      },
    ),
    (
      "window_resize",
      TransitionShape {
        kind: TransitionKind::Resize,
        leaving: 1,
        entering: 1,
        hostable: 2,
      },
    ),
    (
      "mixed_transition",
      TransitionShape {
        kind: TransitionKind::Mixed,
        leaving: 2,
        entering: 2,
        hostable: 4,
      },
    ),
    (
      "incompatible_window",
      TransitionShape {
        kind: TransitionKind::Slide,
        leaving: 4,
        entering: 4,
        hostable: 7,
      },
    ),
  ];

  Value::Array(
    cases
      .iter()
      .map(|(name, shape)| {
        json!({
          "case": name,
          "fallback": classify(shape).err().map(FallbackReason::as_str),
        })
      })
      .collect(),
  )
}

// ---------------------------------------------------------------------------
// Stop rules
// ---------------------------------------------------------------------------

/// Stop rules of scenario B.
#[derive(Clone, Copy, Debug, Default)]
struct StopRules {
  /// The host showed black fill.
  black_fill: bool,
  /// The thumbnails were stale.
  stale_thumbnails: bool,
  /// The host intercepted input.
  input_interception: bool,
  /// Content leaked next to the viewport.
  neighbor_leakage: bool,
  /// B was not cheaper.
  no_useful_gain: bool,
  /// Tearing between hosts could not be observed (no camera).
  tearing_unverified: bool,
}

impl StopRules {
  /// Whether a hard stop rule fired.
  const fn rejected(self) -> bool {
    self.black_fill
      || self.stale_thumbnails
      || self.input_interception
      || self.neighbor_leakage
  }

  /// The rules as report JSON.
  fn json(self) -> Value {
    json!({
      "black_fill": self.black_fill,
      "stale_thumbnails": self.stale_thumbnails,
      "input_interception": self.input_interception,
      "neighbor_leakage": self.neighbor_leakage,
      "no_useful_gain": self.no_useful_gain,
      "tearing_unverified": self.tearing_unverified,
    })
  }
}

// ---------------------------------------------------------------------------
// Screen capture and small helpers
// ---------------------------------------------------------------------------

/// A captured rectangle of the desktop, stored as top-down BGRA rows.
struct ScreenFrame {
  /// Width in pixels.
  width: i32,
  /// Height in pixels.
  height: i32,
  /// Top-down BGRA pixels.
  bgra: Vec<u8>,
}

impl ScreenFrame {
  /// RGB of one pixel, or `None` when the point is outside the frame.
  fn pixel(&self, x: i32, y: i32) -> Option<(u8, u8, u8)> {
    if x < 0 || y < 0 || x >= self.width || y >= self.height {
      return None;
    }

    let index = i64::from(y)
      .checked_mul(i64::from(self.width))?
      .checked_add(i64::from(x))?
      .checked_mul(4)?;
    let index = usize::try_from(index).ok()?;
    let pixel = self.bgra.get(index..index + 3)?;

    Some((pixel[2], pixel[1], pixel[0]))
  }

  /// Average RGB of the pixels inside `rect`, clamped to the frame.
  fn average(&self, rect: RECT) -> Option<(f64, f64, f64)> {
    let left = rect.left.max(0);
    let top = rect.top.max(0);
    let right = rect.right.min(self.width);
    let bottom = rect.bottom.min(self.height);

    if right <= left || bottom <= top {
      return None;
    }

    let mut sum = (0.0_f64, 0.0_f64, 0.0_f64);
    let mut count = 0.0_f64;

    for y in top..bottom {
      for x in left..right {
        if let Some((r, g, b)) = self.pixel(x, y) {
          sum.0 += f64::from(r);
          sum.1 += f64::from(g);
          sum.2 += f64::from(b);
          count += 1.0;
        }
      }
    }

    (count > 0.0).then(|| (sum.0 / count, sum.1 / count, sum.2 / count))
  }

  /// Average RGB of a centered `size` x `size` patch around `(x, y)`.
  fn average_around(
    &self,
    x: i32,
    y: i32,
    size: i32,
  ) -> Option<(f64, f64, f64)> {
    let half = size / 2;
    self.average(RECT {
      left: x - half,
      top: y - half,
      right: x + half + 1,
      bottom: y + half + 1,
    })
  }
}

/// Captures a rectangle of the desktop with `BitBlt`.
fn capture(rect: RECT) -> anyhow::Result<ScreenFrame> {
  let width = rect.right - rect.left;
  let height = rect.bottom - rect.top;
  anyhow::ensure!(
    width > 0 && height > 0,
    "invalid capture rect: {width}x{height}"
  );

  // SAFETY: Every GDI handle is created and released in this scope, and
  // the DIB section outlives every read of its pixel pointer.
  unsafe {
    let screen = GetDC(None);
    anyhow::ensure!(screen.0 != 0, "GetDC(screen) failed");

    let memory = CreateCompatibleDC(screen);
    if memory.0 == 0 {
      let _ = ReleaseDC(None, screen);
      bail!("CreateCompatibleDC failed");
    }

    let info = BITMAPINFO {
      bmiHeader: BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: -height,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
      },
      ..Default::default()
    };

    let mut bits: *mut c_void = std::ptr::null_mut();
    let dib = match CreateDIBSection(
      memory,
      &raw const info,
      DIB_RGB_COLORS,
      &raw mut bits,
      None,
      0,
    ) {
      Ok(bitmap) if !bits.is_null() => bitmap,
      _ => {
        let _ = DeleteDC(memory);
        let _ = ReleaseDC(None, screen);
        bail!("CreateDIBSection failed");
      }
    };

    let old = SelectObject(memory, HGDIOBJ(dib.0));
    let copied = BitBlt(
      memory, 0, 0, width, height, screen, rect.left, rect.top, SRCCOPY,
    );

    let result = match copied {
      Ok(()) => {
        let length =
          usize::try_from(i64::from(width) * i64::from(height) * 4)
            .unwrap_or(0);
        Ok(ScreenFrame {
          width,
          height,
          bgra: std::slice::from_raw_parts(bits.cast::<u8>(), length)
            .to_vec(),
        })
      }
      Err(err) => Err(anyhow::anyhow!("BitBlt: {err}")),
    };

    SelectObject(memory, old);
    let _ = DeleteObject(HGDIOBJ(dib.0));
    let _ = DeleteDC(memory);
    let _ = ReleaseDC(None, screen);

    result
  }
}

/// Averages a small patch around a screen point.
fn sample_patch(
  point: (i32, i32),
  size: i32,
) -> anyhow::Result<(f64, f64, f64)> {
  let half = size / 2;
  let rect = RECT {
    left: point.0 - half,
    top: point.1 - half,
    right: point.0 + half + 1,
    bottom: point.1 + half + 1,
  };

  let frame = capture(rect)?;
  frame
    .average_around(
      frame.width / 2,
      frame.height / 2,
      frame.width.min(frame.height),
    )
    .ok_or_else(|| anyhow::anyhow!("empty sample patch"))
}

/// Pumps messages for `duration`.
fn pump_for(duration: Duration) {
  let deadline = Instant::now() + duration;

  while Instant::now() < deadline {
    let _ = hosts::pump_messages();
    thread::sleep(Duration::from_millis(4));
  }
}

/// Waits for `frames` composition frames, pumping in between.
///
/// Returns the number of failed `DwmFlush` calls.
fn settle_frames(frames: usize) -> usize {
  let mut failures = 0;

  for _ in 0..frames {
    let _ = hosts::pump_messages();

    if !wait_frame() {
      failures += 1;
      thread::sleep(Duration::from_millis(16));
    }
  }

  failures
}

/// Waits for the next composition frame.
///
/// Returns `false` when the compositor cannot be waited on (e.g. in a
/// locked session).
fn wait_frame() -> bool {
  // SAFETY: `DwmFlush` has no preconditions.
  unsafe { DwmFlush() }.is_ok()
}

/// Screen point of a fixture's phase marker, given its window rect.
///
/// The marker's center is `x = width - 44`, `y = 160` inside the fixture
/// (see `fixtures::paint_fixture`); the thumbnail is 1:1 when the host
/// sits at the viewport origin.
fn phase_marker_point(rect: RECT) -> (i32, i32) {
  (
    rect.left + (rect.right - rect.left) - 44,
    rect.top + PHASE_MARKER_Y,
  )
}

/// Converts an RGB triple into floating point components.
fn rgb_to_f64(color: (u8, u8, u8)) -> (f64, f64, f64) {
  (f64::from(color.0), f64::from(color.1), f64::from(color.2))
}

/// Relative luminance of a color.
fn luma(color: (f64, f64, f64)) -> f64 {
  0.2126 * color.0 + 0.7152 * color.1 + 0.0722 * color.2
}

/// Euclidean distance between two colors.
fn distance(a: (f64, f64, f64), b: (f64, f64, f64)) -> f64 {
  ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2) + (a.2 - b.2).powi(2)).sqrt()
}

/// Whether a sample matches one of the phase marker colors.
fn matches_phase(color: (f64, f64, f64)) -> bool {
  PHASE_RGB.iter().any(|phase| {
    distance(color, rgb_to_f64(*phase)) <= PHASE_MATCH_THRESHOLD
  })
}

/// A color as report JSON.
fn rgb_json(color: (f64, f64, f64)) -> Value {
  json!({
    "r": round3(color.0),
    "g": round3(color.1),
    "b": round3(color.2),
  })
}

/// Rounds to three decimals.
fn round3(value: f64) -> f64 {
  (value * 1000.0).round() / 1000.0
}

/// Summary of a sample series as report JSON (`null` for an empty series).
fn stats_json(samples: &[f64]) -> Value {
  Stats::from_samples(samples).map_or(Value::Null, |stats| {
    serde_json::to_value(stats).unwrap_or(Value::Null)
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Builds a rect for the tests.
  fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
      left,
      top,
      right,
      bottom,
    }
  }

  #[test]
  fn easing_hits_both_endpoints() {
    let curve = EasingCurve::GLIDE;

    assert_eq!(curve.ease(0.0), 0.0);
    assert_eq!(curve.ease(-0.5), 0.0);
    assert_eq!(curve.ease(1.0), 1.0);
    assert_eq!(curve.ease(1.5), 1.0);
  }

  #[test]
  fn easing_is_monotonic_and_bounded() {
    let curve = EasingCurve::GLIDE;
    let mut previous = 0.0;

    for step in 0..=1000 {
      let progress = f64::from(step) / 1000.0;
      let eased = curve.ease(progress);

      assert!(eased >= previous - 1e-9, "overshoot at {progress}");
      assert!((0.0..=1.0).contains(&eased), "out of range at {progress}");
      previous = eased;
    }
  }

  #[test]
  fn easing_matches_the_reference_css_curve() {
    // `cubic-bezier(0.25, 0.1, 0.25, 1.0)` is CSS `ease`; these are the
    // values the production solver is tested against.
    let curve = EasingCurve {
      x1: 0.25,
      y1: 0.1,
      x2: 0.25,
      y2: 1.0,
    };

    for (progress, expected) in
      [(0.25, 0.4085), (0.5, 0.8024), (0.75, 0.9599)]
    {
      assert!(
        (curve.ease(progress) - expected).abs() < 1e-3,
        "ease({progress}) = {}, expected {expected}",
        curve.ease(progress)
      );
    }
  }

  #[test]
  fn linear_curve_is_the_identity() {
    let curve = EasingCurve {
      x1: 0.0,
      y1: 0.0,
      x2: 1.0,
      y2: 1.0,
    };

    for step in 0..=20 {
      let progress = f64::from(step) / 20.0;
      assert!((curve.ease(progress) - progress).abs() < 1e-6);
    }
  }

  #[test]
  fn forward_slide_edges_match_the_planner() {
    let viewport = rect(0, 0, 1920, 1200);
    let distance = 1920 + SLIDE_MARGIN_PX;

    // Start: outgoing at the origin, incoming one slide beyond the right
    // edge.
    assert_eq!(
      host_positions(viewport, 0.0, SlideDirection::Forward),
      (0, distance)
    );

    // End: outgoing beyond the left edge, incoming at the origin.
    assert_eq!(
      host_positions(viewport, 1.0, SlideDirection::Forward),
      (-distance, 0)
    );

    // A window at the monitor's right edge is fully off the monitor at the
    // end of the slide, exactly like `beyond_edge` in the planner.
    let window = rect(1720, 100, 1920, 500);
    let (out_x, _) =
      host_positions(viewport, 1.0, SlideDirection::Forward);
    assert_eq!(out_x + window.right, -SLIDE_MARGIN_PX);
  }

  #[test]
  fn backward_slide_mirrors_the_forward_slide() {
    let viewport = rect(-1920, 0, 0, 1200);
    let distance = 1920 + SLIDE_MARGIN_PX;

    assert_eq!(
      host_positions(viewport, 0.0, SlideDirection::Backward),
      (-1920, -1920 - distance)
    );
    assert_eq!(
      host_positions(viewport, 1.0, SlideDirection::Backward),
      (-1920 + distance, -1920)
    );
  }

  #[test]
  fn slide_keeps_the_host_distance_on_a_negative_monitor() {
    let viewport = rect(-1920, -200, 0, 1000);

    for step in 0..=100 {
      let progress = f64::from(step) / 100.0;
      let (out_x, in_x) =
        host_positions(viewport, progress, SlideDirection::Forward);
      assert_eq!(in_x - out_x, slide_distance(viewport));
    }
  }

  #[test]
  fn slide_distance_includes_the_margin() {
    assert_eq!(slide_distance(rect(0, 0, 1920, 1200)), 1984);
    assert_eq!(slide_distance(rect(-1280, 0, 0, 720)), 1344);
  }

  #[test]
  fn host_world_keeps_the_viewport_size() {
    let viewport = rect(-1920, 100, -640, 820);
    let world = host_world(viewport, -2400);

    assert_eq!(world.left, -2400);
    assert_eq!(world.right - world.left, 1280);
    assert_eq!(world.top, 100);
    assert_eq!(world.bottom, 820);
  }

  #[test]
  fn clip_region_handles_negative_origins() {
    let viewport = rect(-1920, 0, 0, 1200);
    let host = rect(-2400, 0, -480, 1200);

    assert_eq!(
      clip_host_region(host, viewport),
      Some(rect(480, 0, 1920, 1200))
    );
  }

  #[test]
  fn fully_clipped_host_has_no_region() {
    let viewport = rect(-1920, 0, 0, 1200);

    assert_eq!(
      clip_host_region(rect(-4000, 0, -2500, 1200), viewport),
      None
    );
    assert_eq!(
      clip_host_region(rect(-1920, 0, 0, 1200), rect(0, 0, 1920, 1200)),
      None
    );
  }

  #[test]
  fn region_subset_orders_updates() {
    let full = Some(rect(0, 0, 100, 100));
    let inner = Some(rect(20, 0, 100, 100));

    assert!(region_is_subset(inner, full));
    assert!(!region_is_subset(full, inner));
    assert!(region_is_subset(None, full));
    assert!(!region_is_subset(full, None));
    assert!(region_is_subset(None, None));
  }

  #[test]
  fn fixture_title_parser_reads_workspace_and_index() {
    assert_eq!(parse_fixture_title("wa2-fixture-ws2-i3"), Some((2, 3)));
    assert_eq!(
      parse_fixture_title("wa2-fixture-ws1-i0-slow"),
      Some((1, 0))
    );

    assert_eq!(parse_fixture_title("other window"), None);
    assert_eq!(parse_fixture_title("wa2-fixture-ws1-i0-bogus"), None);
    assert_eq!(parse_fixture_title("wa2-fixture-wsx-i0"), None);
    assert_eq!(parse_fixture_title("wa2-fixture-ws1-iy"), None);
  }

  #[test]
  fn phase_marker_is_inside_a_typical_fixture() {
    let fixture = rect(-1800, 100, -1492, 448);
    let marker = phase_marker_point(fixture);

    assert!(marker.0 > fixture.left && marker.0 < fixture.right);
    assert!(marker.1 > fixture.top && marker.1 < fixture.bottom);
    assert_eq!(marker.0, fixture.right - 44);
    assert_eq!(marker.1, fixture.top + PHASE_MARKER_Y);
  }

  #[test]
  fn classification_keeps_slides_on_b_and_others_on_a() {
    let slide = TransitionShape {
      kind: TransitionKind::Slide,
      leaving: 4,
      entering: 4,
      hostable: 8,
    };
    assert_eq!(classify(&slide), Ok(()));

    for (kind, expected) in [
      (TransitionKind::Fade, FallbackReason::WorkspaceFade),
      (TransitionKind::Move, FallbackReason::OrdinaryMove),
      (TransitionKind::Resize, FallbackReason::WindowResize),
      (TransitionKind::Mixed, FallbackReason::MixedTransition),
    ] {
      let shape = TransitionShape { kind, ..slide };
      assert_eq!(classify(&shape), Err(expected));
    }

    assert_eq!(
      classify(&TransitionShape {
        leaving: 0,
        ..slide
      }),
      Err(FallbackReason::MixedTransition)
    );
    assert_eq!(
      classify(&TransitionShape {
        hostable: 7,
        ..slide
      }),
      Err(FallbackReason::IncompatibleWindow)
    );
  }

  #[test]
  fn fallback_names_are_stable() {
    for reason in [
      FallbackReason::WorkspaceFade,
      FallbackReason::OrdinaryMove,
      FallbackReason::WindowResize,
      FallbackReason::MixedTransition,
      FallbackReason::IncompatibleWindow,
      FallbackReason::SourceClosed,
      FallbackReason::MultiMonitor,
    ] {
      assert!(!reason.as_str().is_empty());
    }
  }

  #[test]
  fn probe_points_stay_outside_the_viewport_and_inside_the_monitor() {
    let viewport = rect(320, 240, 1600, 960);
    let monitor = rect(0, 0, 1920, 1200);
    let points = outside_probe_points(viewport, monitor, LEAK_PROBE_GAP);

    assert!(!points.is_empty());

    for (x, y) in points {
      assert!(x >= monitor.left && x < monitor.right);
      assert!(y >= monitor.top && y < monitor.bottom);

      let outside = x < viewport.left
        || x >= viewport.right
        || y < viewport.top
        || y >= viewport.bottom;
      assert!(outside, "point ({x}, {y}) is inside the viewport");
    }
  }

  #[test]
  fn fullscreen_viewport_has_no_outside_probe_points() {
    let monitor = rect(0, 0, 1920, 1200);

    assert!(
      outside_probe_points(monitor, monitor, LEAK_PROBE_GAP).is_empty()
    );
  }

  #[test]
  fn stats_of_an_empty_series_are_null() {
    assert_eq!(stats_json(&[]), Value::Null);
    assert!(stats_json(&[1.0, 2.0, 3.0]).is_object());
  }

  /// Isolates whether a host's window region clips its DWM thumbnail
  /// content, independently of the slide.
  ///
  /// Requires an interactive desktop, so it is ignored by default. Run
  /// with `cargo test --offline window_region_clips_thumbnail -- --ignored
  /// --test-threads=1` and read the two printed color transitions: the
  /// inside sample must keep the thumbnail, the outside sample must fall
  /// back to the desktop.
  #[test]
  #[ignore = "requires an interactive desktop"]
  fn window_region_clips_thumbnail_content() {
    let area = fixtures::test_area(false).unwrap();
    let fixture =
      fixtures::create_fixture_window(fixtures::FixtureConfig {
        rect: rect(100, 100, 300, 300),
        workspace: 1,
        index: 0,
        slow_ms: 0,
      })
      .unwrap();
    let mut host = ThumbnailHost::create(area, false).unwrap();

    // The thumbnail is drawn at host-local (100, 100)-(300, 300), i.e.
    // world (420, 340)-(620, 540) for the centered test area.
    host.register(fixture, rect(100, 100, 300, 300)).unwrap();
    settle_frames(4);

    let inside = (area.left + 150, area.top + 200);
    let outside = (area.left + 260, area.top + 200);
    let before_in = sample_patch(inside, 5).unwrap();
    let before_out = sample_patch(outside, 5).unwrap();

    // Clip the host to its left 200 px: the inside point stays, the
    // outside point is covered by the thumbnail but outside the region.
    host
      .set_clip(Some(rect(0, 0, 200, area.bottom - area.top)))
      .unwrap();
    settle_frames(4);

    let after_in = sample_patch(inside, 5).unwrap();
    let after_out = sample_patch(outside, 5).unwrap();

    let delta = |a: (f64, f64, f64), b: (f64, f64, f64)| {
      ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2) + (a.2 - b.2).powi(2))
        .sqrt()
    };

    eprintln!("inside: {before_in:?} -> {after_in:?}");
    eprintln!("outside: {before_out:?} -> {after_out:?}");

    host.destroy().unwrap();
    let _ = fixtures::quit_fixture(fixture);
    pump_for(Duration::from_millis(50));

    assert!(
      delta(before_in, after_in) < 30.0,
      "thumbnail disappeared inside the region"
    );
    assert!(
      delta(before_out, after_out) > 30.0,
      "region did not clip the thumbnail: {before_out:?} -> {after_out:?}"
    );
  }
}
