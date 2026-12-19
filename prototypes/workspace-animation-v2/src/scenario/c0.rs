//! Scenario C0: animate two generated GPU snapshots.
//!
//! The run proves the workspace-slide animation independently of capture:
//!
//! - A D3D11 device with BGRA support feeds a DirectComposition device
//!   created from its DXGI device, so every GPU resource lives on one
//!   device.
//! - Two distinct synthetic workspaces are painted with the shared fixture
//!   scene ([`fixtures::paint_fixture`]) plus large workspace markers,
//!   uploaded into GlideWM-owned D3D11 textures and copied into two
//!   `IDCompositionSurface`s (an arbitrary D3D11 texture is not accepted
//!   by `SetContent`; a composition surface is).
//! - The probe overlay is a click-through, non-activating topmost window
//!   with a fixed clip on the root visual and one child visual per
//!   workspace.
//! - The `DwmFlush` and `DCompositionWaitForCompositorClock` baselines are
//!   measured before and after the overlay exists, so a pacing anomaly can
//!   be attributed to the environment or to the overlay.
//! - Arm 2 (compositor-driven) submits `IDCompositionAnimation`s built
//!   from the fitted piecewise cubic segments in a single commit and then
//!   only pumps messages until the timeline ends. It runs first and is
//!   fully stopped and reset before arm 1 starts.
//! - Arm 1 (worker-driven) updates both visual offsets from the eased
//!   progress every frame, commits, and measures each submission with QPC
//!   while the selected frame clock paces the loop.
//! - Both arms sample the composed screen (`BitBlt`) at the start, middle
//!   and end pose, so the content is proven visible and moving rather than
//!   only submitted.
//!
//! The curve fit itself lives in [`crate::curve`]: GlideWM's four values
//! are Bézier control points, DirectComposition cubic segments are
//! polynomial coefficients, so the reference is sampled at 1 ms and fitted
//! adaptively.
//!
//! The overlay is created here instead of reusing
//! [`crate::compose::Overlay`]: that type already binds its own
//! DirectComposition device and target to its window, and a window has
//! exactly one composition target, so the GPU scene of this scenario could
//! not bind its DXGI-backed device to it without editing `compose.rs`. The
//! window styles and message handling mirror the V1 DirectComposition
//! overlay (click-through, never activated, ESC cancel through
//! [`compose::pump_messages`]).

use std::{
  ffi::c_void,
  mem::size_of,
  sync::atomic::{AtomicBool, Ordering},
  time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use windows::{
  core::{w, ComInterface, PCWSTR},
  Win32::{
    Foundation::{
      BOOL, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_TIMEOUT,
      WPARAM,
    },
    Graphics::{
      Direct3D::{
        D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
      },
      Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
        ID3D11Texture2D, D3D11_BOX, D3D11_CPU_ACCESS_READ,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
      },
      DirectComposition::{
        DCompositionCreateDevice, DCompositionWaitForCompositorClock,
        IDCompositionAnimation, IDCompositionDevice, IDCompositionSurface,
        IDCompositionTarget, IDCompositionVisual,
        DCOMPOSITION_FRAME_STATISTICS,
      },
      Dwm::DwmFlush,
      Dxgi::{
        Common::{
          DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM,
          DXGI_SAMPLE_DESC,
        },
        IDXGIDevice, IDXGISurface,
      },
      Gdi::{
        BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection,
        CreateFontW, CreateSolidBrush, DeleteDC, DeleteObject, EndPaint,
        FillRect, GetDC, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
        TextOutW, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
        DEFAULT_QUALITY, DIB_RGB_COLORS, FF_DONTCARE, HDC, HGDIOBJ,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
      },
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowRect,
      RegisterClassW, ShowWindow, HTTRANSPARENT, SW_SHOWNOACTIVATE,
      WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE,
      WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
      WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
    },
  },
};

use super::Options;
use crate::{
  compose,
  curve::{self, CurveFit, GLIDE_CURVE},
  fixtures,
  geometry::{slide_offsets, SlideDirection},
  metrics::{Qpc, Stats},
  report::{Backend, Environment, Outcome, SwitchRow},
};

/// Slide margin beyond the monitor edge, mirroring
/// `packages/wm/src/animation/geometry.rs`.
const SLIDE_MARGIN_PX: i32 = 64;

/// Fallback pacing when the composition clock cannot be waited on.
const FALLBACK_FRAME: Duration = Duration::from_millis(16);

/// Window class of the C0 overlay.
const OVERLAY_CLASS: PCWSTR = w!("GlideWMProbeV2C0Overlay");

/// Whether the C0 overlay class was registered in this process.
static OVERLAY_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Waits per clock and measurement of the pacing baselines.
const BASELINE_FRAMES: usize = 10;

/// Timeout of one compositor-clock wait, in milliseconds.
const CLOCK_WAIT_TIMEOUT_MS: u32 = 1000;

/// Content-space X centers of the two marker blocks of each workspace.
const MARKER_CENTERS_X: [i32; 2] = [164, 1028];

/// Content-space Y center of the marker blocks.
const MARKER_CENTER_Y: i32 = 196;

/// Edge length of one marker block.
const MARKER_SIZE: i32 = 200;

/// Edge length of the averaged pixel patch.
const SAMPLE_PATCH: i32 = 9;

/// Color distance above which a sampled patch does not match a marker.
const COLOR_MATCH_THRESHOLD: f64 = 60.0;

/// Runs scenario C0.
///
/// Returns the JSON payload consumed by
/// [`crate::report::Report::from_payload`]: the two arm rows, the clock
/// baselines, the pixel verification, the curve comparison, the arm
/// measurements and the commit ledger.
///
/// # Errors
///
/// Returns an error when the curve cannot be fitted, the GPU scene cannot
/// be created, or a DirectComposition operation fails. The scene is torn
/// down on every one of these paths.
pub fn run(options: &Options, environment: &Environment) -> Result<Value> {
  anyhow::ensure!(
    !options.duration.is_zero(),
    "the slide duration must be positive"
  );

  let qpc = Qpc::new().context("initialize QPC")?;
  let area = fixtures::test_area(options.fullscreen)
    .context("compute the test area")?;
  let monitor = primary_monitor(environment).unwrap_or(area);
  let slide = Slide::new(monitor.right - monitor.left, SLIDE_MARGIN_PX);

  // DirectComposition offsets and clips are in device-independent pixels
  // (DIPs), while the slide math is in physical pixels. At the tested 100%
  // DPI the factor is exactly 1.0.
  let dip_scale = primary_monitor_dpi(environment)
    .map_or(1.0_f32, |dpi| 96.0 / dpi as f32);

  // Curve work first: it is pure CPU, and the timeline arm depends on it.
  let samples = curve::glide_progress_samples(options.duration)
    .context("sample the reference curve")?;
  let fit = CurveFit::fit(options.duration, f64::from(slide.distance()))
    .context("fit the DirectComposition segments")?;
  let curve_report = curve_report(&fit, &samples);

  // Pacing baselines before any C0 window or device exists. The shared
  // (empty) probe overlay of the entry point is already up at this point;
  // everything C0 itself creates comes afterwards.
  let desktop = desktop_probes();
  let dwm_before =
    ClockBaseline::measure(&qpc, FrameClock::DwmFlush, BASELINE_FRAMES);
  let clock_before =
    ClockBaseline::measure(&qpc, FrameClock::Compositor, BASELINE_FRAMES);

  let mut counts = CommitCounts::default();
  let mut scene =
    GpuScene::create(area, monitor, slide, dip_scale, &mut counts)
      .context("create the C0 GPU scene")?;

  let dwm_after =
    ClockBaseline::measure(&qpc, FrameClock::DwmFlush, BASELINE_FRAMES);
  let clock_after =
    ClockBaseline::measure(&qpc, FrameClock::Compositor, BASELINE_FRAMES);
  let pace = choose_pace(&dwm_after, &clock_after, environment.refresh_hz);

  // Does the compositor produce a new frame after our commits, or is the
  // composition idle (which would explain stalled `DwmFlush` waits)?
  let frames_before = scene.frame_stats();
  let _ = wait_dwm_frame();
  let frames_after = scene.frame_stats();
  let last_frame_advanced_ms = match (frames_before, frames_after) {
    (Some(before), Some(after)) => {
      Some(round3(after.last_frame_ms - before.last_frame_ms))
    }
    _ => None,
  };

  eprintln!(
    "wa2-c0: frame stats before {frames_before:?} after {frames_after:?} (advanced {last_frame_advanced_ms:?} ms)"
  );

  eprintln!(
    "wa2-c0: dwm_flush before {:?} after {:?}",
    dwm_before.summary(),
    dwm_after.summary()
  );
  eprintln!(
    "wa2-c0: compositor_clock before {:?} after {:?} -> pace {}",
    clock_before.summary(),
    clock_after.summary(),
    pace.name()
  );

  let arms = (|| -> Result<(ArmTrace, Option<ArmTrace>)> {
    let input = ArmInput {
      duration: options.duration,
      slide,
      area,
      clock: pace,
    };

    let timeline =
      scene.run_timeline_arm(input, &fit, &mut counts, &qpc)?;

    if timeline.cancelled {
      return Ok((timeline, None));
    }

    // The timeline is stopped and the pose restored inside its arm, so
    // the worker arm starts from the same state as if it ran alone.
    let worker = scene.run_worker_arm(input, &mut counts, &qpc)?;

    Ok((timeline, Some(worker)))
  })();

  let teardown_errors = scene.close(&mut counts);
  let (timeline, worker) = arms?;

  let cancelled = timeline.cancelled
    || worker.as_ref().is_some_and(|worker| worker.cancelled);

  let mut rows = vec![timeline.row(1, timeline.outcome())];
  if let Some(worker) = &worker {
    rows.push(worker.row(2, worker.outcome()));
  }

  let mut notes = vec![
    json!({ "curve": curve_report }),
    json!({
      "clock_baselines": {
        "before_overlay": {
          "dwm_flush": dwm_before.json(),
          "compositor_clock": clock_before.json(),
        },
        "after_overlay": {
          "dwm_flush": dwm_after.json(),
          "compositor_clock": clock_after.json(),
        },
        "pace_clock": pace.name(),
        "pace_period_ms": pace.period_ms(),
      },
    }),
    json!({ "desktop_probes_before_overlay": desktop }),
    json!({
      "arms": {
        "timeline": timeline.json(),
        "worker": worker.as_ref().map(ArmTrace::json),
      },
    }),
    json!({
      "pixel_verification": {
        "method": "BitBlt of the composed screen at the workspace marker centers; markers are 200 px solid blocks in the fixture palette",
        "threshold": COLOR_MATCH_THRESHOLD,
        "poses": {
          "timeline": timeline.poses.iter().map(PoseSample::json).collect::<Vec<_>>(),
          "worker": worker.as_ref().map(|worker| worker.poses.iter().map(PoseSample::json).collect::<Vec<_>>()),
        },
      },
    }),
    json!({ "commits": counts.json() }),
    json!({ "teardown_errors": teardown_errors }),
    json!({
      "commit_ledger": "setup = the scene build, one start pose per arm, the timeline reset and the pixel pose pass; worker_ticks = one per paced frame plus the endpoint frame; timeline_start = the single commit that starts both offset animations; cancellation = one when the cancel key stopped an arm; teardown = the final detach commit",
    }),
    json!({
      "switch_rows": "the rows describe the two animation arms over two synthetic workspaces, not real workspace switches; the timeline arm has no per-tick samples by design",
    }),
    json!({
      "arm_fields": "all arm times are milliseconds since the arm start; setup_ms: timeline = start pose, animation construction and the single start commit, worker = the start-pose commit; the timeline submit_ms is that one start commit",
    }),
    json!({
      "content": "two IDCompositionSurfaces (B8G8R8A8_UNORM, premultiplied) filled from D3D11 textures, bound with SetContent",
    }),
    json!({
      "options_used": {
        "duration_ms": options.duration.as_secs_f64() * 1000.0,
        "fullscreen": options.fullscreen,
        "unused": ["windows", "slow_ms", "warmups", "switches", "capture_timeout_ms", "seed"],
      },
    }),
    json!({
      "driver": scene.driver,
      "monitor": rect_json(monitor),
      "overlay": rect_json(area),
      "slide_distance_px": slide.distance(),
      "dip_scale": dip_scale,
      "composition_rate_hz": scene.composition_rate(),
      "frame_stats": {
        "after_create": frames_before.map(FrameStats::json),
        "after_one_flush": frames_after.map(FrameStats::json),
        "last_frame_advanced_ms": last_frame_advanced_ms,
      },
      "surface_checks": scene.surface_checks.iter().map(SurfaceCheck::json).collect::<Vec<_>>(),
    }),
  ];

  if !fit.met_target {
    notes.push(json!(
      "the piecewise fit did not meet the 1 px target: the worker arm is the valid animation path and the timeline arm must not be trusted for motion"
    ));
  }

  if timeline.cancelled {
    notes.push(json!("emergency cancel key stopped the timeline arm"));
  } else if worker.as_ref().is_some_and(|worker| worker.cancelled) {
    notes.push(json!("emergency cancel key stopped the worker arm"));
  }

  Ok(json!({
    "status": if cancelled { "cancelled" } else { "ok" },
    "switches": rows,
    "notes": notes,
  }))
}

/// Bounds of the primary monitor, when the fingerprint knows them.
fn primary_monitor(environment: &Environment) -> Option<RECT> {
  environment
    .monitors
    .iter()
    .find(|monitor| monitor.primary)
    .or_else(|| environment.monitors.first())
    .map(|monitor| RECT {
      left: monitor.bounds.left,
      top: monitor.bounds.top,
      right: monitor.bounds.right,
      bottom: monitor.bounds.bottom,
    })
    .filter(|rect| rect.right > rect.left && rect.bottom > rect.top)
}

/// Effective DPI of the primary monitor, when the fingerprint knows it.
fn primary_monitor_dpi(environment: &Environment) -> Option<u32> {
  environment
    .monitors
    .iter()
    .find(|monitor| monitor.primary)
    .or_else(|| environment.monitors.first())
    .and_then(|monitor| monitor.dpi)
    .filter(|dpi| *dpi > 0)
}

/// Samples a few screen points before the C0 overlay exists.
///
/// Distinguishes "the content is invisible" from "this session cannot
/// capture the screen": if even a fixture window center reads black, the
/// capture environment, not the composition, is the problem.
fn desktop_probes() -> Value {
  let mut points = vec![
    ("screen_center", (960, 600)),
    ("taskbar", (960, 1195)),
    ("top_left", (10, 10)),
  ];

  if let Some(fixture) = fixture_probe_point() {
    points.push(("fixture_center", fixture));
  }

  json!(
    points
      .iter()
      .map(|(name, point)| json!({
        "name": name,
        "point": [point.0, point.1],
        "observed_rgb": sample_patch(*point, SAMPLE_PATCH).ok().map(rgb_json),
      }))
      .collect::<Vec<_>>()
  )
}

/// Center of the first fixture window, when one exists.
fn fixture_probe_point() -> Option<(i32, i32)> {
  let window = fixtures::fixture_windows().first().copied()?;
  let mut rect = RECT::default();
  // SAFETY: `rect` is a valid out-pointer; an invalid handle fails.
  unsafe { GetWindowRect(window, &raw mut rect) }.ok()?;

  Some(((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2))
}

/// The horizontal slide of the two workspace visuals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slide {
  /// Width of the monitor the slide belongs to.
  monitor_width: i32,
  /// Margin beyond the monitor edge.
  margin: i32,
}

impl Slide {
  /// Creates a slide for a monitor of `monitor_width` pixels.
  const fn new(monitor_width: i32, margin: i32) -> Self {
    Self {
      monitor_width,
      margin,
    }
  }

  /// Distance both workspaces travel: monitor width plus the margin.
  fn distance(self) -> i32 {
    self.monitor_width.max(0).saturating_add(self.margin.max(0))
  }

  /// Rounded X offsets `(outgoing, incoming)` at eased `progress`.
  fn offsets(self, progress: f64) -> (i32, i32) {
    slide_offsets(
      0,
      self.monitor_width,
      self.margin,
      progress,
      SlideDirection::Forward,
    )
  }
}

/// Clock a frame wait is paced on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum FrameClock {
  /// `DwmFlush`, the clock the A/B scenarios pace on.
  DwmFlush,
  /// `DCompositionWaitForCompositorClock`, the DirectComposition clock.
  Compositor,
  /// Software pacer at the monitor refresh period, used when neither
  /// compositor clock actually waits.
  Qpc(Duration),
}

impl FrameClock {
  /// Name used in reports.
  const fn name(self) -> &'static str {
    match self {
      Self::DwmFlush => "dwm_flush",
      Self::Compositor => "compositor_clock",
      Self::Qpc(_) => "qpc_refresh",
    }
  }

  /// Period of the software pacer, in milliseconds.
  fn period_ms(self) -> Option<f64> {
    match self {
      Self::Qpc(period) => Some(period.as_secs_f64() * 1000.0),
      Self::DwmFlush | Self::Compositor => None,
    }
  }

  /// Waits for the next frame of this clock.
  ///
  /// Returns `false` when the wait failed or timed out.
  fn wait(self) -> bool {
    match self {
      Self::DwmFlush => wait_dwm_frame(),
      Self::Compositor => {
        // SAFETY: The function has no preconditions; a null handle
        // array waits on the compositor clock alone.
        let result = unsafe {
          DCompositionWaitForCompositorClock(None, CLOCK_WAIT_TIMEOUT_MS)
        };
        result != WAIT_TIMEOUT.0
      }
      Self::Qpc(period) => {
        std::thread::sleep(period);
        true
      }
    }
  }
}

/// Waits for the next DWM composition frame.
///
/// Returns `false` when the compositor cannot be waited on.
fn wait_dwm_frame() -> bool {
  // SAFETY: `DwmFlush` has no preconditions.
  unsafe { DwmFlush() }.is_ok()
}

/// Picks the clock the arms pace on.
///
/// The compositor clock is the documented clock for DirectComposition
/// content and wins whenever it actually waits at a sane cadence.
/// `DwmFlush` is the A/B reference clock and wins when it respects the
/// refresh even on an idle desktop. When neither waits (an idle or
/// non-presenting session can make `DwmFlush` block for ~250 ms and the
/// compositor clock return immediately), a software pacer at the monitor
/// refresh period keeps the tick count and intervals meaningful; the
/// per-tick submission measurement is unchanged either way.
fn choose_pace(
  dwm: &ClockBaseline,
  compositor: &ClockBaseline,
  refresh_hz: Option<f64>,
) -> FrameClock {
  const STALL_MS: f64 = 50.0;
  const MIN_WAIT_MS: f64 = 5.0;

  // A clock that returns immediately did not wait at all, so it cannot
  // pace a loop even though its numbers look perfect.
  let compositor_waits = compositor
    .median()
    .is_some_and(|median| median >= MIN_WAIT_MS);
  if compositor_waits
    && compositor.max().is_some_and(|max| max <= STALL_MS)
  {
    return FrameClock::Compositor;
  }

  if dwm.max().is_some_and(|max| max <= STALL_MS) {
    return FrameClock::DwmFlush;
  }

  let period = refresh_hz
    .filter(|hz| *hz > 1.0)
    .map_or(Duration::from_millis(16), |hz| {
      Duration::from_secs_f64(1.0 / hz)
    });
  FrameClock::Qpc(period)
}

/// Wait times of one clock, measured in a row.
#[derive(Clone, Debug, Default)]
struct ClockBaseline {
  /// Individual wait times in milliseconds.
  waits_ms: Vec<f64>,
  /// Waits that failed or timed out.
  failures: u32,
}

impl ClockBaseline {
  /// Measures `frames` waits of `clock`, pumping messages in between.
  fn measure(qpc: &Qpc, clock: FrameClock, frames: usize) -> Self {
    let mut baseline = Self::default();

    for _ in 0..frames {
      let _ = compose::pump_messages();
      let start = qpc.now();
      if clock.wait() {
        baseline.waits_ms.push(qpc.ms_between(start, qpc.now()));
      } else {
        baseline.failures = baseline.failures.saturating_add(1);
      }
    }

    baseline
  }

  /// Smallest wait, if any.
  fn min(&self) -> Option<f64> {
    self.waits_ms.iter().copied().reduce(f64::min)
  }

  /// Largest wait, if any.
  fn max(&self) -> Option<f64> {
    self.waits_ms.iter().copied().reduce(f64::max)
  }

  /// Median wait, if any.
  fn median(&self) -> Option<f64> {
    Stats::from_samples(&self.waits_ms).map(|stats| stats.median)
  }

  /// One-line summary for the interactive output.
  fn summary(&self) -> String {
    let stats = Stats::from_samples(&self.waits_ms);
    format!(
      "n={} min={:.1} median={:.1} max={:.1} failures={}",
      self.waits_ms.len(),
      self.min().unwrap_or(0.0),
      stats.map_or(0.0, |stats| stats.median),
      self.max().unwrap_or(0.0),
      self.failures
    )
  }

  /// The baseline as report JSON.
  fn json(&self) -> Value {
    let stats = Stats::from_samples(&self.waits_ms);

    json!({
      "n": self.waits_ms.len(),
      "failures": self.failures,
      "min_ms": self.min(),
      "median_ms": stats.map(|stats| stats.median),
      "max_ms": self.max(),
      "waits_ms": self.waits_ms,
    })
  }
}

/// Category of one DirectComposition commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitKind {
  /// Building the visual tree, resetting a pose or verifying pixels.
  Setup,
  /// One worker-driven animation tick.
  WorkerTick,
  /// The single commit that starts both timeline animations.
  TimelineStart,
  /// Restoring a static pose after a cancel.
  Cancellation,
  /// Detaching the visual tree.
  Teardown,
}

/// Number of commits per category.
#[derive(Clone, Copy, Debug, Default)]
struct CommitCounts {
  /// Setup commits.
  setup: u32,
  /// Worker-driven commits, one per animation tick.
  worker_ticks: u32,
  /// Commits that started the compositor timeline.
  timeline_start: u32,
  /// Commits that restored a static pose after a cancel.
  cancellation: u32,
  /// Commits that detached the visual tree.
  teardown: u32,
}

impl CommitCounts {
  /// Records one successful commit.
  fn record(&mut self, kind: CommitKind) {
    let slot = match kind {
      CommitKind::Setup => &mut self.setup,
      CommitKind::WorkerTick => &mut self.worker_ticks,
      CommitKind::TimelineStart => &mut self.timeline_start,
      CommitKind::Cancellation => &mut self.cancellation,
      CommitKind::Teardown => &mut self.teardown,
    };
    *slot = slot.saturating_add(1);
  }

  /// Total number of commits.
  fn total(&self) -> u32 {
    self
      .setup
      .saturating_add(self.worker_ticks)
      .saturating_add(self.timeline_start)
      .saturating_add(self.cancellation)
      .saturating_add(self.teardown)
  }

  /// The ledger as report JSON.
  fn json(&self) -> Value {
    json!({
      "setup": self.setup,
      "worker_ticks": self.worker_ticks,
      "timeline_start": self.timeline_start,
      "cancellation": self.cancellation,
      "teardown": self.teardown,
      "total": self.total(),
    })
  }
}

/// One sampled marker color.
#[derive(Clone, Copy, Debug)]
struct MarkerSample {
  /// Workspace the marker belongs to.
  workspace: u32,
  /// Index of the marker block (`0` left, `1` right).
  marker: usize,
  /// Screen point that was sampled.
  point: (i32, i32),
  /// Color the marker was painted with.
  expected: (u8, u8, u8),
  /// Averaged observed color, when the sample succeeded.
  observed: Option<(f64, f64, f64)>,
  /// RGB distance between observed and expected.
  distance: Option<f64>,
}

impl MarkerSample {
  /// Whether the sample matches the expected marker color.
  fn matches(&self) -> bool {
    self
      .distance
      .is_some_and(|distance| distance <= COLOR_MATCH_THRESHOLD)
  }

  /// The sample as report JSON.
  fn json(&self) -> Value {
    json!({
      "workspace": self.workspace,
      "marker": self.marker,
      "point": [self.point.0, self.point.1],
      "expected_rgb": [self.expected.0, self.expected.1, self.expected.2],
      "observed_rgb": self.observed.map(rgb_json),
      "distance": self.distance.map(round3),
      "matches": self.matches(),
    })
  }
}

/// Samples taken at one pose of one arm.
#[derive(Clone, Debug)]
struct PoseSample {
  /// Arm the pose belongs to.
  arm: &'static str,
  /// Pose name (`start`, `mid` or `end`).
  pose: &'static str,
  /// Milliseconds since the arm start when the screen was sampled.
  at_ms: f64,
  /// Eased progress the expected offsets were computed from.
  progress: f64,
  /// Visual offsets in physical pixels.
  offsets: (i32, i32),
  /// Milliseconds the sampling itself took.
  sample_ms: f64,
  /// Samples of the visible markers.
  markers: Vec<MarkerSample>,
  /// Control sample just outside the overlay, to tell a black overlay
  /// from a black desktop.
  control: ControlSample,
}

/// A sample outside the overlay.
#[derive(Clone, Copy, Debug)]
struct ControlSample {
  /// Screen point that was sampled.
  point: (i32, i32),
  /// Averaged observed color.
  observed: Option<(f64, f64, f64)>,
}

impl ControlSample {
  /// The sample as report JSON.
  fn json(self) -> Value {
    json!({
      "point": [self.point.0, self.point.1],
      "observed_rgb": self.observed.map(rgb_json),
    })
  }
}

impl PoseSample {
  /// Whether every visible marker matched its expected color.
  fn matches(&self) -> bool {
    !self.markers.is_empty()
      && self.markers.iter().all(MarkerSample::matches)
  }

  /// The pose as report JSON.
  fn json(&self) -> Value {
    json!({
      "arm": self.arm,
      "pose": self.pose,
      "at_ms": round3(self.at_ms),
      "sample_ms": round3(self.sample_ms),
      "progress": self.progress,
      "offsets": [self.offsets.0, self.offsets.1],
      "visible_markers": self.markers.len(),
      "matches": self.matches(),
      "markers": self.markers.iter().map(MarkerSample::json).collect::<Vec<_>>(),
      "control": self.control.json(),
    })
  }
}

/// Marker sample points visible inside the overlay for a pair of offsets.
///
/// Returns `(workspace, marker index, screen point)` for every marker
/// whose center is at least one sample patch inside the overlay; markers
/// outside it are clipped away by the composition and not sampled.
fn visible_markers(
  offsets: (i32, i32),
  area: RECT,
) -> Vec<(u32, usize, (i32, i32))> {
  let mut points = Vec::new();

  for (workspace, offset) in [(1_u32, offsets.0), (2_u32, offsets.1)] {
    for (marker, center) in MARKER_CENTERS_X.iter().enumerate() {
      let x = area.left.saturating_add(*center).saturating_add(offset);
      let y = area.top.saturating_add(MARKER_CENTER_Y);

      if x >= area.left + SAMPLE_PATCH
        && x < area.right - SAMPLE_PATCH
        && y >= area.top + SAMPLE_PATCH
        && y < area.bottom - SAMPLE_PATCH
      {
        points.push((workspace, marker, (x, y)));
      }
    }
  }

  points
}

/// Samples the composed screen at a pose of an arm.
///
/// The expected marker positions follow from the rounded visual offsets of
/// the pose; markers outside the overlay are not sampled.
fn sample_pose(
  arm: &'static str,
  pose: &'static str,
  at_ms: f64,
  progress: f64,
  slide: Slide,
  area: RECT,
) -> PoseSample {
  let sampling_start = std::time::Instant::now();
  let offsets = slide.offsets(progress);
  let mut markers = Vec::new();

  for (workspace, marker, point) in visible_markers(offsets, area) {
    let expected = fixtures::phase_rgb(workspace - 1);
    let observed = sample_patch(point, SAMPLE_PATCH).ok();
    let distance = observed.map(|observed| {
      color_distance(
        observed,
        (
          f64::from(expected.0),
          f64::from(expected.1),
          f64::from(expected.2),
        ),
      )
    });

    markers.push(MarkerSample {
      workspace,
      marker,
      point,
      expected,
      observed,
      distance,
    });
  }

  PoseSample {
    arm,
    pose,
    at_ms,
    progress,
    offsets,
    sample_ms: sampling_start.elapsed().as_secs_f64() * 1000.0,
    markers,
    control: {
      let point = (
        area.left.saturating_sub(40).max(1),
        area.top.saturating_add(MARKER_CENTER_Y),
      );
      ControlSample {
        point,
        observed: sample_patch(point, SAMPLE_PATCH).ok(),
      }
    },
  }
}

/// Euclidean RGB distance.
fn color_distance(a: (f64, f64, f64), b: (f64, f64, f64)) -> f64 {
  let dr = a.0 - b.0;
  let dg = a.1 - b.1;
  let db = a.2 - b.2;
  (dr * dr + dg * dg + db * db).sqrt()
}

/// Measurements of one animation arm.
#[derive(Clone, Debug)]
struct ArmTrace {
  /// Arm name used in reports (`worker` or `timeline`).
  name: &'static str,
  /// Milliseconds of the arm's setup (see the note in the payload).
  setup_ms: f64,
  /// Per-tick submission times (worker arm) or the one start commit
  /// (timeline arm), as durations.
  submits_ms: Vec<f64>,
  /// Intervals between paced ticks (worker arm only), as durations.
  intervals_ms: Vec<f64>,
  /// Number of submitted ticks.
  ticks: usize,
  /// Ticks whose rounded offsets repeated the previous ones.
  duplicate_frames: u32,
  /// Milliseconds from the arm start to the first submitted update.
  first_submit_ms: Option<f64>,
  /// Milliseconds from the arm start to the first tick whose rounded
  /// offsets moved.
  first_motion_ms: Option<f64>,
  /// Milliseconds from the arm start to the end of motion.
  motion_end_ms: f64,
  /// Frames waited on the composition clock.
  frames_waited: u32,
  /// Failed clock waits.
  flush_failures: u32,
  /// Whether the emergency cancel key stopped the arm.
  cancelled: bool,
  /// Ticks at which the compositor reported a newly composed frame.
  composition_frames: u32,
  /// Ticks at which the compositor statistics could be read.
  composition_samples: u32,
  /// Pixel samples taken during the arm.
  poses: Vec<PoseSample>,
}

impl ArmTrace {
  /// An empty trace of the named arm.
  fn new(name: &'static str) -> Self {
    Self {
      name,
      setup_ms: 0.0,
      submits_ms: Vec::new(),
      intervals_ms: Vec::new(),
      ticks: 0,
      duplicate_frames: 0,
      first_submit_ms: None,
      first_motion_ms: None,
      motion_end_ms: 0.0,
      frames_waited: 0,
      flush_failures: 0,
      cancelled: false,
      composition_frames: 0,
      composition_samples: 0,
      poses: Vec::new(),
    }
  }

  /// Final state of the arm.
  fn outcome(&self) -> Outcome {
    if self.cancelled {
      Outcome::Cancelled
    } else {
      Outcome::Completed
    }
  }

  /// Number of sampled poses that did not match.
  fn mismatched_poses(&self) -> usize {
    self.poses.iter().filter(|pose| !pose.matches()).count()
  }

  /// The arm as report JSON.
  fn json(&self) -> Value {
    json!({
      "name": self.name,
      "setup_ms": round3(self.setup_ms),
      "ticks": self.ticks,
      "submit_ms": stats_json(&self.submits_ms),
      "interval_ms": stats_json(&self.intervals_ms),
      "first_submit_ms": self.first_submit_ms.map(round3),
      "first_motion_ms": self.first_motion_ms.map(round3),
      "motion_end_ms": round3(self.motion_end_ms),
      "frames_waited": self.frames_waited,
      "flush_failures": self.flush_failures,
      "duplicate_frames": self.duplicate_frames,
      "cancelled": self.cancelled,
      "composition_frames": self.composition_frames,
      "composition_samples": self.composition_samples,
      "pixel_poses": self.poses.len(),
      "pixel_mismatches": self.mismatched_poses(),
    })
  }

  /// Summary row of the arm.
  fn row(&self, switch_id: u64, outcome: Outcome) -> SwitchRow {
    let mut row = SwitchRow::new(switch_id, Backend::C0, 2);
    row.first_submit_ms = self.first_submit_ms;
    row.first_visible_motion_ms = self.first_motion_ms;
    row.motion_end_ms = Some(self.motion_end_ms);
    row.max_gap_ms =
      Stats::from_samples(&self.intervals_ms).map(|stats| stats.max);
    row.duplicate_frames =
      (self.ticks > 0).then_some(self.duplicate_frames);
    row.outcome = Some(outcome);
    row
  }
}

/// Fixed inputs shared by both animation arms.
#[derive(Clone, Copy, Debug)]
struct ArmInput {
  /// Slide duration.
  duration: Duration,
  /// Slide geometry.
  slide: Slide,
  /// Overlay rectangle.
  area: RECT,
  /// Pacing clock.
  clock: FrameClock,
}

/// The GPU-backed scene of C0: overlay window, D3D11 device,
/// DirectComposition tree and the two workspace surfaces.
struct GpuScene {
  /// Overlay window, owned by the creating thread.
  window: HWND,
  /// D3D11 device shared with the DirectComposition device; kept alive
  /// for the whole scene.
  _device: ID3D11Device,
  /// Immediate context of the device; kept alive with it.
  _context: ID3D11DeviceContext,
  /// DirectComposition device created from the DXGI device.
  dcomp: IDCompositionDevice,
  /// Composition target bound to `window`.
  target: IDCompositionTarget,
  /// Root visual carrying the fixed clip; kept alive with the target.
  _root: IDCompositionVisual,
  /// Visual of the outgoing workspace.
  outgoing: IDCompositionVisual,
  /// Visual of the incoming workspace.
  incoming: IDCompositionVisual,
  /// Source textures of the workspace images; kept alive for the run.
  _content: Vec<ID3D11Texture2D>,
  /// Composition surfaces bound to the visuals; kept alive with them.
  _surfaces: Vec<IDCompositionSurface>,
  /// Readback of the two surfaces right after their update.
  surface_checks: [SurfaceCheck; 2],
  /// Physical pixels to DirectComposition DIPs (`96 / dpi`).
  dip_scale: f32,
  /// Name of the D3D11 driver in use (`hardware` or `warp`).
  driver: &'static str,
}

impl GpuScene {
  /// Creates the overlay, the device chain and the two workspace visuals.
  ///
  /// `area` is the overlay rectangle, `monitor` the size of the synthetic
  /// workspace images and `slide` the distance the visuals travel.
  ///
  /// # Errors
  ///
  /// Returns an error when the window, device, surface or visual cannot be
  /// created. Everything created so far is released by the guard.
  fn create(
    area: RECT,
    monitor: RECT,
    slide: Slide,
    dip_scale: f32,
    counts: &mut CommitCounts,
  ) -> Result<Self> {
    let width =
      u32::try_from(area.right - area.left).context("overlay width")?;
    let height =
      u32::try_from(area.bottom - area.top).context("overlay height")?;
    let content_width = u32::try_from(monitor.right - monitor.left)
      .context("monitor width")?;
    let content_height = u32::try_from(monitor.bottom - monitor.top)
      .context("monitor height")?;

    let window = create_overlay_window(area)?;

    let D3d11 {
      device,
      context,
      driver,
    } = create_d3d11_device()?;

    let dxgi: IDXGIDevice = device
      .cast()
      .context("cast the D3D11 device to IDXGIDevice")?;

    // SAFETY: The DXGI device outlives the call, the window was created on
    // this thread and every returned COM object is kept alive by `self`.
    let dcomp: IDCompositionDevice =
      unsafe { DCompositionCreateDevice(&dxgi) }
        .context("DCompositionCreateDevice")?;
    let target =
      unsafe { dcomp.CreateTargetForHwnd(window, BOOL::from(true)) }
        .context("CreateTargetForHwnd")?;
    let root =
      unsafe { dcomp.CreateVisual() }.context("CreateVisual(root)")?;
    let clip = unsafe { dcomp.CreateRectangleClip() }
      .context("CreateRectangleClip")?;

    // SAFETY: All objects belong to `dcomp` and `clip` is fully
    // initialized before the commit below.
    unsafe {
      clip.SetLeft2(0.0).context("clip left")?;
      clip.SetTop2(0.0).context("clip top")?;
      #[allow(clippy::cast_precision_loss)]
      clip
        .SetRight2(width as f32 * dip_scale)
        .context("clip right")?;
      #[allow(clippy::cast_precision_loss)]
      clip
        .SetBottom2(height as f32 * dip_scale)
        .context("clip bottom")?;
      root.SetClip(&clip).context("SetClip(root)")?;
      target.SetRoot(&root).context("SetRoot(root)")?;
    }

    let outgoing =
      unsafe { dcomp.CreateVisual() }.context("CreateVisual(outgoing)")?;
    let incoming =
      unsafe { dcomp.CreateVisual() }.context("CreateVisual(incoming)")?;

    // SAFETY: The visuals belong to `dcomp`; the incoming one is placed
    // above the outgoing one.
    unsafe {
      root
        .AddVisual(&outgoing, BOOL::from(true), None)
        .context("AddVisual(outgoing)")?;
      root
        .AddVisual(&incoming, BOOL::from(true), Some(&outgoing))
        .context("AddVisual(incoming)")?;
    }

    let outgoing_image =
      render_workspace_image(1, content_width, content_height)?;
    let incoming_image =
      render_workspace_image(2, content_width, content_height)?;
    let outgoing_texture = upload_texture(&device, &outgoing_image)?;
    let incoming_texture = upload_texture(&device, &incoming_image)?;
    let (outgoing_surface, outgoing_check) = create_content_surface(
      &dcomp,
      &context,
      &outgoing_texture,
      content_width,
      content_height,
    )?;
    let (incoming_surface, incoming_check) = create_content_surface(
      &dcomp,
      &context,
      &incoming_texture,
      content_width,
      content_height,
    )?;

    // SAFETY: The surfaces belong to `dcomp` and the visuals belong to the
    // same device.
    unsafe {
      outgoing
        .SetContent(&outgoing_surface)
        .context("SetContent(outgoing)")?;
      incoming
        .SetContent(&incoming_surface)
        .context("SetContent(incoming)")?;
      outgoing.SetOffsetY2(0.0).context("offset Y(outgoing)")?;
      incoming.SetOffsetY2(0.0).context("offset Y(incoming)")?;
    }

    let scene = Self {
      window,
      _device: device,
      _context: context,
      dcomp,
      target,
      _root: root,
      outgoing,
      incoming,
      _content: vec![outgoing_texture, incoming_texture],
      _surfaces: vec![outgoing_surface, incoming_surface],
      surface_checks: [outgoing_check, incoming_check],
      dip_scale,
      driver,
    };
    scene.set_x_offsets(0.0, to_f32(slide.distance()))?;
    scene.commit(counts, CommitKind::Setup)?;

    Ok(scene)
  }

  /// Sets the X offsets of both workspace visuals.
  ///
  /// The offsets are physical pixels and converted to the DIPs
  /// DirectComposition takes.
  ///
  /// # Errors
  ///
  /// Returns an error when a visual no longer belongs to the device.
  fn set_x_offsets(&self, outgoing: f32, incoming: f32) -> Result<()> {
    // SAFETY: Both visuals belong to the scene's device.
    unsafe {
      self
        .outgoing
        .SetOffsetX2(outgoing * self.dip_scale)
        .context("SetOffsetX(outgoing)")?;
      self
        .incoming
        .SetOffsetX2(incoming * self.dip_scale)
        .context("SetOffsetX(incoming)")?;
    }
    Ok(())
  }

  /// Commits every pending change and records the commit category.
  ///
  /// # Errors
  ///
  /// Returns an error when the device cannot commit; the ledger only
  /// counts successful commits.
  fn commit(
    &self,
    counts: &mut CommitCounts,
    kind: CommitKind,
  ) -> Result<()> {
    // SAFETY: The device is live.
    unsafe { self.dcomp.Commit() }.context("DirectComposition Commit")?;
    counts.record(kind);
    Ok(())
  }

  /// Records whether the compositor produced a new frame since the last
  /// observation.
  ///
  /// A composed-frame time that does not advance while the arm animates
  /// means the composition is idle: the content is not being presented.
  fn observe_composition(
    &self,
    trace: &mut ArmTrace,
    last: &mut Option<f64>,
  ) {
    let Some(stats) = self.frame_stats() else {
      return;
    };

    trace.composition_samples =
      trace.composition_samples.saturating_add(1);
    if last.is_none_or(|previous| {
      (stats.last_frame_ms - previous).abs() > f64::EPSILON
    }) {
      trace.composition_frames =
        trace.composition_frames.saturating_add(1);
    }
    *last = Some(stats.last_frame_ms);
  }

  /// Composition rate reported by the DirectComposition device, in Hz.
  fn composition_rate(&self) -> Option<f64> {
    self.frame_stats().and_then(|stats| stats.rate_hz)
  }

  /// Snapshot of the DirectComposition frame statistics.
  fn frame_stats(&self) -> Option<FrameStats> {
    let mut stats = DCOMPOSITION_FRAME_STATISTICS::default();
    // SAFETY: `stats` is a valid out-pointer.
    unsafe { self.dcomp.GetFrameStatistics(&raw mut stats) }.ok()?;

    #[allow(clippy::cast_precision_loss)]
    let frequency = stats.timeFrequency.max(1) as f64;
    let rate = stats.currentCompositionRate;

    #[allow(clippy::cast_precision_loss)]
    Some(FrameStats {
      last_frame_ms: stats.lastFrameTime as f64 * 1000.0 / frequency,
      current_ms: stats.currentTime as f64 * 1000.0 / frequency,
      next_frame_ms: stats.nextEstimatedFrameTime as f64 * 1000.0
        / frequency,
      rate_hz: (rate.Denominator != 0)
        .then(|| f64::from(rate.Numerator) / f64::from(rate.Denominator)),
    })
  }

  /// Arm 2: builds both offset animations from the fitted segments, starts
  /// them in one commit and waits for the timeline while pumping messages.
  ///
  /// The arm runs first. It leaves the visuals at the start pose with no
  /// animation attached, so the worker arm is unaffected by it.
  ///
  /// # Errors
  ///
  /// Returns an error when an animation cannot be created or assigned.
  fn run_timeline_arm(
    &self,
    input: ArmInput,
    fit: &CurveFit,
    counts: &mut CommitCounts,
    qpc: &Qpc,
  ) -> Result<ArmTrace> {
    let ArmInput {
      duration,
      slide,
      area,
      clock,
    } = input;
    let duration_ms = duration.as_secs_f64() * 1000.0;
    let distance = f64::from(slide.distance());
    let start_position = slide.offsets(0.0);
    let mut trace = ArmTrace::new("timeline");

    // Static start pose, sampled before the animation exists.
    let setup_start = qpc.now();
    self
      .set_x_offsets(to_f32(start_position.0), to_f32(start_position.1))?;
    self.commit(counts, CommitKind::Setup)?;
    let _ = wait_dwm_frame();
    let _ = compose::pump_messages();

    // Pixel sampling is slow in a session that does not present (each
    // `BitBlt` can take a frame or more), so it is excluded from the arm
    // timings below.
    let mut sampled_ms = 0.0;
    let sample_start = qpc.now();
    trace.poses.push(sample_pose(
      "timeline",
      "start",
      qpc.ms_between(setup_start, sample_start),
      0.0,
      slide,
      area,
    ));
    sampled_ms += qpc.ms_between(sample_start, qpc.now());

    let outgoing = self
      .create_animation(fit, 0.0, -distance)
      .context("outgoing")?;
    let incoming = self
      .create_animation(fit, distance, 0.0)
      .context("incoming")?;

    // Both offsets start in the same commit: set the animations, then
    // commit once.
    let submit_start = qpc.now();
    // SAFETY: Both visuals belong to the scene's device and the animations
    // stay alive until the commit has consumed them.
    unsafe {
      self
        .outgoing
        .SetOffsetX(&outgoing)
        .context("SetOffsetX(outgoing, animation)")?;
      self
        .incoming
        .SetOffsetX(&incoming)
        .context("SetOffsetX(incoming, animation)")?;
    }
    self.commit(counts, CommitKind::TimelineStart)?;
    trace
      .submits_ms
      .push(qpc.ms_between(submit_start, qpc.now()));
    trace.first_submit_ms =
      Some(qpc.ms_between(setup_start, submit_start) - sampled_ms);
    trace.setup_ms = qpc.ms_between(setup_start, qpc.now()) - sampled_ms;

    // Wait for the timeline. The loop keeps the message loop responsive
    // but submits nothing: no rendering while the compositor animates.
    // The mid and end poses are sampled on the way.
    let start = qpc.now();
    let targets = [("mid", duration_ms / 2.0), ("end", duration_ms)];
    let mut next = 0;
    let mut last_composed: Option<f64> = None;
    loop {
      if compose::pump_messages() {
        trace.cancelled = true;
        break;
      }

      if clock.wait() {
        trace.frames_waited = trace.frames_waited.saturating_add(1);
      } else {
        trace.flush_failures = trace.flush_failures.saturating_add(1);
        std::thread::sleep(FALLBACK_FRAME);
      }

      self.observe_composition(&mut trace, &mut last_composed);

      let elapsed_ms = qpc.ms_between(start, qpc.now());
      while next < targets.len() && elapsed_ms >= targets[next].1 {
        let progress =
          GLIDE_CURVE.ease((elapsed_ms / duration_ms).clamp(0.0, 1.0));
        let at_ms = qpc.ms_between(setup_start, qpc.now());
        let sample_start = qpc.now();
        trace.poses.push(sample_pose(
          "timeline",
          targets[next].0,
          at_ms,
          progress,
          slide,
          area,
        ));
        sampled_ms += qpc.ms_between(sample_start, qpc.now());
        next += 1;
      }

      if next >= targets.len() {
        break;
      }
    }
    trace.motion_end_ms =
      qpc.ms_between(setup_start, qpc.now()) - sampled_ms;

    // Stop the animation and restore a known pose for the next arm.
    self
      .set_x_offsets(to_f32(start_position.0), to_f32(start_position.1))?;
    if trace.cancelled {
      self.commit(counts, CommitKind::Cancellation)?;
    } else {
      self.commit(counts, CommitKind::Setup)?;
    }

    Ok(trace)
  }

  /// Arm 1: updates both offsets from the eased progress every frame and
  /// commits, paced by `clock` and measured with QPC.
  ///
  /// Runs after the timeline arm has been stopped and reset.
  ///
  /// # Errors
  ///
  /// Returns an error when a DirectComposition call fails.
  fn run_worker_arm(
    &self,
    input: ArmInput,
    counts: &mut CommitCounts,
    qpc: &Qpc,
  ) -> Result<ArmTrace> {
    let ArmInput {
      duration,
      slide,
      area,
      clock,
    } = input;
    let duration_ms = duration.as_secs_f64() * 1000.0;
    let start_position = slide.offsets(0.0);
    let mut trace = ArmTrace::new("worker");

    // Pixel verification at exact poses, outside the measured loop.
    for (pose, progress) in [("start", 0.0), ("mid", 0.5), ("end", 1.0)] {
      let pose_start = qpc.now();
      let offsets = slide.offsets(progress);
      self.set_x_offsets(to_f32(offsets.0), to_f32(offsets.1))?;
      self.commit(counts, CommitKind::Setup)?;
      let _ = wait_dwm_frame();
      let _ = compose::pump_messages();
      trace.poses.push(sample_pose(
        "worker",
        pose,
        qpc.ms_between(pose_start, qpc.now()),
        progress,
        slide,
        area,
      ));
    }

    // Static start pose; this commit is the arm's setup.
    let setup_start = qpc.now();
    self
      .set_x_offsets(to_f32(start_position.0), to_f32(start_position.1))?;
    self.commit(counts, CommitKind::Setup)?;
    trace.setup_ms = qpc.ms_between(setup_start, qpc.now());

    let start = qpc.now();
    let mut last_tick = start;
    let mut last_position = start_position;
    let mut last_composed: Option<f64> = None;

    loop {
      if compose::pump_messages() {
        trace.cancelled = true;
        break;
      }

      let tick_start = qpc.now();
      let elapsed_ms = qpc.ms_between(start, tick_start);

      if elapsed_ms >= duration_ms {
        break;
      }

      let progress = GLIDE_CURVE.ease(elapsed_ms / duration_ms);
      let position = slide.offsets(progress);

      let submit_start = qpc.now();
      self.set_x_offsets(to_f32(position.0), to_f32(position.1))?;
      self.commit(counts, CommitKind::WorkerTick)?;
      let submit_ms = qpc.ms_between(submit_start, qpc.now());

      trace.ticks += 1;
      trace.submits_ms.push(submit_ms);
      trace
        .intervals_ms
        .push(qpc.ms_between(last_tick, tick_start));
      last_tick = tick_start;

      if position == last_position {
        trace.duplicate_frames = trace.duplicate_frames.saturating_add(1);
      } else if trace.first_motion_ms.is_none() {
        trace.first_motion_ms =
          Some(qpc.ms_between(setup_start, tick_start));
      }
      last_position = position;

      if trace.first_submit_ms.is_none() {
        trace.first_submit_ms =
          Some(qpc.ms_between(setup_start, submit_start));
      }
      trace.motion_end_ms = qpc.ms_between(setup_start, tick_start);

      // Pace the next tick on the composition clock.
      if clock.wait() {
        trace.frames_waited = trace.frames_waited.saturating_add(1);
      } else {
        trace.flush_failures = trace.flush_failures.saturating_add(1);
        std::thread::sleep(FALLBACK_FRAME);
      }

      self.observe_composition(&mut trace, &mut last_composed);
    }

    if trace.cancelled {
      // Restore a static start pose; the one commit is a cancellation.
      self.set_x_offsets(
        to_f32(start_position.0),
        to_f32(start_position.1),
      )?;
      self.commit(counts, CommitKind::Cancellation)?;
    } else {
      // Land exactly on the endpoint, outside the paced ticks.
      let end = slide.offsets(1.0);
      self.set_x_offsets(to_f32(end.0), to_f32(end.1))?;
      self.commit(counts, CommitKind::WorkerTick)?;
      trace.motion_end_ms = qpc.ms_between(setup_start, qpc.now());
    }

    Ok(trace)
  }

  /// Creates one animation that runs an offset from `from` to `to` along
  /// the fitted curve.
  ///
  /// `from` and `to` are physical pixels and converted to the DIPs
  /// DirectComposition takes.
  ///
  /// # Errors
  ///
  /// Returns an error when the fit has no segments, or an animation call
  /// fails.
  fn create_animation(
    &self,
    fit: &CurveFit,
    from: f64,
    to: f64,
  ) -> Result<IDCompositionAnimation> {
    anyhow::ensure!(
      !fit.segments.is_empty(),
      "the curve fit produced no segments"
    );

    let from = from * f64::from(self.dip_scale);
    let to = to * f64::from(self.dip_scale);

    // SAFETY: The device is live; the animation is kept alive by the
    // returned value and the visual that references it.
    let animation = unsafe { self.dcomp.CreateAnimation() }
      .context("CreateAnimation")?;

    for fitted in &fit.segments {
      let segment = fitted.segment.scaled(from, to);
      // SAFETY: `animation` is a live animation object of this device.
      unsafe {
        animation.AddCubic(
          segment.begin_s,
          segment.c0,
          segment.c1,
          segment.c2,
          segment.c3,
        )
      }
      .with_context(|| {
        format!("AddCubic at {:.1} ms", segment.begin_s * 1000.0)
      })?;
    }

    // Hold the final value after the last segment instead of letting the
    // last polynomial extrapolate.
    // SAFETY: `animation` is live.
    unsafe { animation.End(fit.duration.as_secs_f64(), to as f32) }
      .context("End the animation")?;

    Ok(animation)
  }

  /// Tears the visual tree down on the owner thread and destroys the
  /// overlay.
  ///
  /// Returns the teardown errors; the final commit is counted in `counts`.
  fn close(&mut self, counts: &mut CommitCounts) -> Vec<String> {
    let mut errors = Vec::new();

    // One final commit empties the composition target.
    if let Err(err) = unsafe { self.target.SetRoot(None) } {
      errors.push(format!("SetRoot(None): {err}"));
    }
    match unsafe { self.dcomp.Commit() } {
      Ok(()) => counts.record(CommitKind::Teardown),
      Err(err) => errors.push(format!("teardown commit: {err}")),
    }

    let _ = wait_dwm_frame();
    let _ = compose::pump_messages();

    if self.window.0 != 0 {
      // SAFETY: The window was created on this thread and is destroyed
      // exactly once.
      if let Err(err) = unsafe { DestroyWindow(self.window) } {
        errors.push(format!("DestroyWindow: {err}"));
      }
      self.window = HWND::default();
    }

    errors
  }
}

impl Drop for GpuScene {
  /// Destroys the overlay if [`GpuScene::close`] did not run.
  fn drop(&mut self) {
    if self.window.0 != 0 {
      // SAFETY: The window was created on this thread and is destroyed
      // exactly once.
      let _ = unsafe { DestroyWindow(self.window) };
      self.window = HWND::default();
    }
  }
}

/// Snapshot of the DirectComposition frame statistics, in milliseconds.
#[derive(Clone, Copy, Debug)]
struct FrameStats {
  /// Time of the last composed frame.
  last_frame_ms: f64,
  /// Current composition clock.
  current_ms: f64,
  /// Estimated time of the next frame.
  next_frame_ms: f64,
  /// Composition rate in Hz, when known.
  rate_hz: Option<f64>,
}

impl FrameStats {
  /// The snapshot as report JSON.
  fn json(self) -> Value {
    json!({
      "last_frame_ms": round3(self.last_frame_ms),
      "current_ms": round3(self.current_ms),
      "next_frame_ms": round3(self.next_frame_ms),
      "rate_hz": self.rate_hz,
    })
  }
}

/// D3D11 device, its immediate context and the driver that produced them.
struct D3d11 {
  /// The device.
  device: ID3D11Device,
  /// Immediate context of the device.
  context: ID3D11DeviceContext,
  /// Driver in use, `hardware` or `warp`.
  driver: &'static str,
}

/// Creates a D3D11 device with BGRA support.
///
/// Hardware first; WARP is the documented software fallback for machines
/// (or sessions) without a usable GPU.
///
/// # Errors
///
/// Returns an error when neither driver yields a device.
fn create_d3d11_device() -> Result<D3d11> {
  let mut failures = Vec::new();

  for (driver_type, driver) in [
    (D3D_DRIVER_TYPE_HARDWARE, "hardware"),
    (D3D_DRIVER_TYPE_WARP, "warp"),
  ] {
    match try_create_d3d11(driver_type) {
      Ok((device, context)) => {
        return Ok(D3d11 {
          device,
          context,
          driver,
        })
      }
      Err(err) => failures.push(format!("{driver}: {err:#}")),
    }
  }

  bail!("no D3D11 device could be created ({})", failures.join("; "))
}

/// Tries one D3D11 driver type.
///
/// # Errors
///
/// Returns an error when the driver cannot create a device or context.
fn try_create_d3d11(
  driver_type: D3D_DRIVER_TYPE,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
  let mut device = None;
  let mut context = None;

  // SAFETY: Both out-pointers are valid writable options; a null adapter
  // selects the default one and the BGRA flag enables B8G8R8A8 textures.
  unsafe {
    D3D11CreateDevice(
      None,
      driver_type,
      windows::Win32::Foundation::HINSTANCE::default(),
      D3D11_CREATE_DEVICE_BGRA_SUPPORT,
      None,
      D3D11_SDK_VERSION,
      Some(&raw mut device),
      None,
      Some(&raw mut context),
    )
  }
  .map_err(|err| anyhow!("D3D11CreateDevice({driver_type:?}): {err}"))?;

  let device = device
    .ok_or_else(|| anyhow!("D3D11CreateDevice returned no device"))?;
  let context = context
    .ok_or_else(|| anyhow!("D3D11CreateDevice returned no context"))?;

  Ok((device, context))
}

/// A synthetic workspace image in BGRA with opaque alpha.
struct WorkspaceImage {
  /// Width in pixels.
  width: u32,
  /// Height in pixels.
  height: u32,
  /// Tightly packed BGRA rows.
  pixels: Vec<u8>,
}

/// Paints one synthetic workspace into a top-down 32-bit DIB.
///
/// The scene is the shared fixture painting (checkerboard, frame, header,
/// color patches, fine text, phase marker) plus a large workspace ID band
/// and two solid marker blocks, so the two workspaces are unmistakably
/// different and can be sampled from the composed screen.
///
/// # Errors
///
/// Returns an error when the DIB or its device context cannot be created.
fn render_workspace_image(
  workspace: u32,
  width: u32,
  height: u32,
) -> Result<WorkspaceImage> {
  let width_i = i32::try_from(width).context("workspace width")?;
  let height_i = i32::try_from(height).context("workspace height")?;
  anyhow::ensure!(
    width_i > 0 && height_i > 0,
    "workspace image has an empty size: {width}x{height}"
  );

  let header = BITMAPINFOHEADER {
    biSize: u32::try_from(size_of::<BITMAPINFOHEADER>())
      .context("bitmap header size")?,
    biWidth: width_i,
    // Negative height selects a top-down DIB, matching texture rows.
    biHeight: -height_i,
    biPlanes: 1,
    biBitCount: 32,
    biCompression: BI_RGB.0,
    ..Default::default()
  };
  let info = BITMAPINFO {
    bmiHeader: header,
    ..Default::default()
  };

  let mut bits: *mut c_void = std::ptr::null_mut();

  // SAFETY: `info` is a fully initialized bitmap header, `bits` is a valid
  // out-pointer and every GDI object is released before returning.
  unsafe {
    let dc = CreateCompatibleDC(None);
    anyhow::ensure!(!dc.is_invalid(), "CreateCompatibleDC failed");

    let bitmap = match CreateDIBSection(
      dc,
      &raw const info,
      DIB_RGB_COLORS,
      &raw mut bits,
      None,
      0,
    ) {
      Ok(bitmap) => bitmap,
      Err(err) => {
        let _ = DeleteDC(dc);
        return Err(anyhow!("CreateDIBSection: {err}"));
      }
    };

    let previous = SelectObject(dc, HGDIOBJ(bitmap.0));
    fixtures::paint_fixture(
      dc,
      width_i,
      height_i,
      workspace,
      0,
      workspace.wrapping_sub(1),
    );
    paint_workspace_label(dc, workspace, width_i, height_i);
    paint_workspace_markers(dc, workspace);
    let _ = SelectObject(dc, previous);

    let image = if bits.is_null() {
      Err(anyhow!("CreateDIBSection returned no pixel buffer"))
    } else {
      let len = usize::try_from(width)
        .ok()
        .and_then(|width| {
          usize::try_from(height)
            .ok()
            .and_then(|height| width.checked_mul(height)?.checked_mul(4))
        })
        .ok_or_else(|| anyhow!("workspace image is too large"))?;
      let raw = std::slice::from_raw_parts(bits.cast::<u8>(), len);
      let mut pixels = raw.to_vec();
      // GDI leaves the alpha byte at zero; the composition surface is
      // premultiplied, so opaque alpha keeps the painted colors exact.
      for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
      }
      Ok(WorkspaceImage {
        width,
        height,
        pixels,
      })
    };

    let _ = DeleteObject(HGDIOBJ(bitmap.0));
    let _ = DeleteDC(dc);

    image
  }
}

/// Draws the large workspace ID band onto the DIB.
///
/// The font scales with the image width so the label fits narrower
/// monitors as well.
///
/// # Safety
///
/// `hdc` must be a valid device context of the DIB and the font objects
/// are released before returning.
unsafe fn paint_workspace_label(
  hdc: HDC,
  workspace: u32,
  width: i32,
  height: i32,
) {
  let font_height = (width / 12).clamp(48, 180);
  let text_y = (height - 40 - font_height).max(0);
  let band = RECT {
    left: 0,
    top: (text_y - 20).max(0),
    right: width,
    bottom: (height - 20).max(0),
  };
  let brush =
    CreateSolidBrush(COLORREF(fixtures::colorref(fixtures::HEADER_RGB)));
  if brush.0 != 0 {
    FillRect(hdc, &band, brush);
    let _ = DeleteObject(HGDIOBJ(brush.0));
  }

  let font = CreateFontW(
    font_height,
    0,
    0,
    0,
    900,
    0,
    0,
    0,
    DEFAULT_CHARSET.0.into(),
    OUT_DEFAULT_PRECIS.0.into(),
    CLIP_DEFAULT_PRECIS.0.into(),
    DEFAULT_QUALITY.0.into(),
    u32::from(DEFAULT_PITCH.0 | FF_DONTCARE.0),
    w!("Consolas"),
  );
  if font.0 == 0 {
    return;
  }

  let previous = SelectObject(hdc, HGDIOBJ(font.0));
  let _ = SetBkMode(hdc, TRANSPARENT);
  let _ =
    SetTextColor(hdc, COLORREF(fixtures::colorref(fixtures::TEXT_RGB)));

  let text = format!("WORKSPACE {workspace}");
  let wide: Vec<u16> = text.encode_utf16().collect();
  let _ = TextOutW(hdc, 40, text_y, &wide);

  let _ = SelectObject(hdc, previous);
  let _ = DeleteObject(HGDIOBJ(font.0));
}

/// Draws the solid marker blocks sampled by the pixel verification.
///
/// Each workspace gets two blocks in its phase color at
/// [`MARKER_CENTERS_X`] and [`MARKER_CENTER_Y`], inside the area visible
/// by default.
///
/// # Safety
///
/// `hdc` must be a valid device context of the DIB and the brush is
/// released before returning.
unsafe fn paint_workspace_markers(hdc: HDC, workspace: u32) {
  let rgb = fixtures::phase_rgb(workspace.wrapping_sub(1));
  let brush = CreateSolidBrush(COLORREF(fixtures::colorref(rgb)));
  if brush.0 == 0 {
    return;
  }

  let half = MARKER_SIZE / 2;
  for center in MARKER_CENTERS_X {
    let rect = RECT {
      left: center - half,
      top: MARKER_CENTER_Y - half,
      right: center + half,
      bottom: MARKER_CENTER_Y + half,
    };
    FillRect(hdc, &rect, brush);
  }

  let _ = DeleteObject(HGDIOBJ(brush.0));
}

/// Uploads a workspace image into an immutable D3D11 texture.
///
/// # Errors
///
/// Returns an error when the texture cannot be created.
fn upload_texture(
  device: &ID3D11Device,
  image: &WorkspaceImage,
) -> Result<ID3D11Texture2D> {
  let desc = D3D11_TEXTURE2D_DESC {
    Width: image.width,
    Height: image.height,
    MipLevels: 1,
    ArraySize: 1,
    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
    SampleDesc: DXGI_SAMPLE_DESC {
      Count: 1,
      Quality: 0,
    },
    Usage: D3D11_USAGE_DEFAULT,
    BindFlags: 0,
    CPUAccessFlags: 0,
    MiscFlags: 0,
  };
  let data = D3D11_SUBRESOURCE_DATA {
    pSysMem: image.pixels.as_ptr().cast(),
    SysMemPitch: image.width.saturating_mul(4),
    SysMemSlicePitch: 0,
  };

  let mut texture = None;
  // SAFETY: `desc` and `data` outlive the call, the data buffer covers
  // `height` rows of `SysMemPitch` bytes and the out-pointer is valid.
  unsafe {
    device.CreateTexture2D(
      &raw const desc,
      Some(&raw const data),
      Some(&raw mut texture),
    )
  }
  .context("CreateTexture2D")?;

  texture.ok_or_else(|| anyhow!("CreateTexture2D returned no texture"))
}

/// What a composition surface contained after its update.
#[derive(Clone, Copy, Debug)]
struct SurfaceCheck {
  /// Marker-center pixel read back from the surface (BGRA), when the
  /// readback succeeded.
  marker_bgra: Option<(u8, u8, u8, u8)>,
  /// Whether the surface texture lives on the probe's D3D11 device.
  same_device: bool,
}

impl SurfaceCheck {
  /// The check as report JSON.
  fn json(&self) -> Value {
    json!({
      "marker_bgra": self.marker_bgra.map(|(b, g, r, a)| json!([b, g, r, a])),
      "same_device": self.same_device,
    })
  }
}

/// Creates a composition surface and copies `content` into it.
///
/// A composition surface is what `IDCompositionVisual::SetContent`
/// accepts; the update goes through `BeginDraw`/`EndDraw` and a GPU copy
/// on the shared D3D11 device. The marker pixel is read back before
/// `EndDraw`, so the report can tell an empty surface from an undisplayed
/// one.
///
/// # Errors
///
/// Returns an error when the surface cannot be created or the copy cannot
/// be issued.
fn create_content_surface(
  dcomp: &IDCompositionDevice,
  context: &ID3D11DeviceContext,
  content: &ID3D11Texture2D,
  width: u32,
  height: u32,
) -> Result<(IDCompositionSurface, SurfaceCheck)> {
  // SAFETY: The device is live and the arguments describe a supported
  // BGRA surface.
  let surface = unsafe {
    dcomp.CreateSurface(
      width,
      height,
      DXGI_FORMAT_B8G8R8A8_UNORM,
      DXGI_ALPHA_MODE_PREMULTIPLIED,
    )
  }
  .context("CreateSurface")?;

  let mut offset = POINT::default();
  // SAFETY: A null update rect means the whole surface and `offset` is a
  // valid out-pointer.
  let dxgi_surface: IDXGISurface =
    unsafe { surface.BeginDraw(None, &raw mut offset) }
      .context("BeginDraw")?;

  // Every successful `BeginDraw` must be matched by exactly one `EndDraw`,
  // including on the error path of the copy.
  let drawn = dxgi_surface
    .cast::<ID3D11Texture2D>()
    .context("cast the composition surface to ID3D11Texture2D")
    .and_then(|destination| {
      // SAFETY: Both textures belong to the same device, the surface is
      // being drawn on and the source texture is fully initialized.
      unsafe {
        context.CopySubresourceRegion(
          &destination,
          0,
          0,
          0,
          0,
          content,
          0,
          None,
        );
      }

      read_back(
        context,
        &destination,
        u32::try_from(MARKER_CENTERS_X[0]).unwrap_or(0),
        u32::try_from(MARKER_CENTER_Y).unwrap_or(0),
      )
    });

  // SAFETY: Matches the successful `BeginDraw` above.
  let end = unsafe { surface.EndDraw() }.context("EndDraw");

  let check = drawn?;
  end?;

  Ok((surface, check))
}

/// Reads one pixel of a surface texture back through a staging texture.
///
/// # Errors
///
/// Returns an error when the device identity or the readback cannot be
/// queried.
fn read_back(
  context: &ID3D11DeviceContext,
  texture: &ID3D11Texture2D,
  x: u32,
  y: u32,
) -> Result<SurfaceCheck> {
  // SAFETY: Both getters return owned COM references.
  let context_device =
    unsafe { context.GetDevice() }.context("GetDevice(context)")?;
  let texture_device =
    unsafe { texture.GetDevice() }.context("GetDevice(surface)")?;
  let same_device = context_device == texture_device;

  let mut source = D3D11_TEXTURE2D_DESC::default();
  // SAFETY: `source` is a valid out-pointer.
  unsafe { texture.GetDesc(&raw mut source) };

  let desc = D3D11_TEXTURE2D_DESC {
    Width: 1,
    Height: 1,
    MipLevels: 1,
    ArraySize: 1,
    Format: source.Format,
    SampleDesc: DXGI_SAMPLE_DESC {
      Count: 1,
      Quality: 0,
    },
    Usage: D3D11_USAGE_STAGING,
    BindFlags: 0,
    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
    MiscFlags: 0,
  };

  let mut staging = None;
  // SAFETY: `desc` is fully initialized and the out-pointer is valid.
  unsafe {
    context_device.CreateTexture2D(
      &raw const desc,
      None,
      Some(&raw mut staging),
    )
  }
  .context("CreateTexture2D(readback)")?;
  let staging = staging
    .ok_or_else(|| anyhow!("CreateTexture2D(readback) returned none"))?;

  let region = D3D11_BOX {
    left: x,
    top: y,
    front: 0,
    right: x + 1,
    bottom: y + 1,
    back: 1,
  };
  // SAFETY: The region is inside the source texture and the staging
  // texture is a 1x1 copy destination.
  unsafe {
    context.CopySubresourceRegion(
      &staging,
      0,
      0,
      0,
      0,
      texture,
      0,
      Some(&raw const region),
    );
  }

  let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
  // SAFETY: The staging texture was created for CPU read.
  let map = unsafe {
    context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
  };

  let marker_bgra = match map {
    Ok(()) if !mapped.pData.is_null() => {
      // SAFETY: One row of one BGRA pixel was mapped.
      let bytes = unsafe {
        std::slice::from_raw_parts(mapped.pData.cast::<u8>(), 4)
      };
      Some((bytes[0], bytes[1], bytes[2], bytes[3]))
    }
    _ => None,
  };

  if map.is_ok() {
    // SAFETY: Matches the successful `Map`.
    unsafe { context.Unmap(&staging, 0) };
  }

  Ok(SurfaceCheck {
    marker_bgra,
    same_device,
  })
}

/// One captured screen rectangle in BGRA.
struct ScreenPatch {
  /// Tightly packed BGRA rows.
  bgra: Vec<u8>,
}

impl ScreenPatch {
  /// Average RGB of the whole patch.
  fn average(&self) -> Option<(f64, f64, f64)> {
    if self.bgra.is_empty() {
      return None;
    }

    let mut sum = (0.0_f64, 0.0_f64, 0.0_f64);
    let mut count = 0.0_f64;

    for pixel in self.bgra.as_chunks::<4>().0 {
      // The buffer is BGRA; return RGB to match the fixture palette.
      sum.0 += f64::from(pixel[2]);
      sum.1 += f64::from(pixel[1]);
      sum.2 += f64::from(pixel[0]);
      count += 1.0;
    }

    (count > 0.0).then(|| (sum.0 / count, sum.1 / count, sum.2 / count))
  }
}

/// Captures a rectangle of the composed desktop with `BitBlt`.
///
/// # Errors
///
/// Returns an error when the rectangle is empty or the capture fails.
fn capture_rect(rect: RECT) -> Result<ScreenPatch> {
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
        biSize: u32::try_from(size_of::<BITMAPINFOHEADER>())
          .context("bitmap header size")?,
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

    let previous = SelectObject(memory, HGDIOBJ(dib.0));
    let copied = BitBlt(
      memory, 0, 0, width, height, screen, rect.left, rect.top, SRCCOPY,
    );

    let result = match copied {
      Ok(()) => {
        let length =
          usize::try_from(i64::from(width) * i64::from(height) * 4)
            .unwrap_or(0);
        Ok(ScreenPatch {
          bgra: std::slice::from_raw_parts(bits.cast::<u8>(), length)
            .to_vec(),
        })
      }
      Err(err) => Err(anyhow!("BitBlt: {err}")),
    };

    SelectObject(memory, previous);
    let _ = DeleteObject(HGDIOBJ(dib.0));
    let _ = DeleteDC(memory);
    let _ = ReleaseDC(None, screen);

    result
  }
}

/// Averages a small patch around a screen point.
///
/// # Errors
///
/// Returns an error when the patch cannot be captured or is empty.
fn sample_patch(point: (i32, i32), size: i32) -> Result<(f64, f64, f64)> {
  let half = size / 2;
  let patch = capture_rect(RECT {
    left: point.0 - half,
    top: point.1 - half,
    right: point.0 + half + 1,
    bottom: point.1 + half + 1,
  })?;

  patch
    .average()
    .ok_or_else(|| anyhow!("empty sample patch at {point:?}"))
}

/// Creates a click-through, non-activating topmost overlay of `area`.
///
/// The window has no layered style: its pixels come from the composition
/// tree only, like the V1 DirectComposition overlay.
///
/// # Errors
///
/// Returns an error when the class cannot be registered or the window
/// cannot be created.
fn create_overlay_window(area: RECT) -> Result<HWND> {
  register_overlay_class()?;

  let width = area.right - area.left;
  let height = area.bottom - area.top;
  anyhow::ensure!(
    width > 0 && height > 0,
    "overlay has an empty rect: {width}x{height}"
  );

  // SAFETY: The module instance belongs to this process, the class was
  // registered above and every handle stays on this thread.
  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| anyhow!("GetModuleHandleW: {err}"))?;

    let window = CreateWindowExW(
      WS_EX_NOACTIVATE
        | WS_EX_TOOLWINDOW
        | WS_EX_TOPMOST
        | WS_EX_TRANSPARENT
        | WS_EX_NOREDIRECTIONBITMAP,
      OVERLAY_CLASS,
      w!("wa2-c0-overlay"),
      WS_POPUP | WS_VISIBLE,
      area.left,
      area.top,
      width,
      height,
      None,
      None,
      instance,
      None,
    );

    if window.0 == 0 {
      return Err(anyhow!(
        "CreateWindowExW(C0 overlay) failed: {}",
        windows::core::Error::from_win32()
      ));
    }

    let _ = ShowWindow(window, SW_SHOWNOACTIVATE);

    Ok(window)
  }
}

/// Registers the C0 overlay class once per process.
fn register_overlay_class() -> Result<()> {
  if OVERLAY_REGISTERED.load(Ordering::Acquire) {
    return Ok(());
  }

  // SAFETY: The class is registered with the module instance of this
  // process and the window procedure has the required signature.
  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| anyhow!("GetModuleHandleW: {err}"))?;
    let class = WNDCLASSW {
      lpszClassName: OVERLAY_CLASS,
      lpfnWndProc: Some(overlay_proc),
      hInstance: instance.into(),
      ..Default::default()
    };
    if RegisterClassW(&raw const class) == 0 {
      return Err(anyhow!(
        "RegisterClassW(C0 overlay) failed: {}",
        windows::core::Error::from_win32()
      ));
    }
  }

  OVERLAY_REGISTERED.store(true, Ordering::Release);
  Ok(())
}

/// Window procedure of the C0 overlay.
///
/// The window paints nothing (DirectComposition owns its content), never
/// erases its background and answers hit tests as transparent, so it can
/// never intercept input.
unsafe extern "system" fn overlay_proc(
  window: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match message {
    WM_PAINT => {
      // Validate the update region even though nothing is painted;
      // otherwise `WM_PAINT` is synthesized again forever.
      let mut paint = PAINTSTRUCT::default();
      let _ = BeginPaint(window, &raw mut paint);
      let _ = EndPaint(window, &raw const paint);
      LRESULT(0)
    }
    WM_ERASEBKGND => LRESULT(1),
    WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
    _ => DefWindowProcW(window, message, wparam, lparam),
  }
}

/// Converts an integer offset into the `f32` DirectComposition takes.
fn to_f32(value: i32) -> f32 {
  #[allow(clippy::cast_precision_loss)]
  let value = value as f32;
  value
}

/// A rectangle as report JSON.
fn rect_json(rect: RECT) -> Value {
  json!({
    "left": rect.left,
    "top": rect.top,
    "right": rect.right,
    "bottom": rect.bottom,
  })
}

/// An RGB triple as report JSON.
fn rgb_json(color: (f64, f64, f64)) -> Value {
  json!([round3(color.0), round3(color.1), round3(color.2)])
}

/// The curve comparison as report JSON.
///
/// Contains the fit summary (overall and first-150 ms error, target), the
/// worst 1 ms sample and one entry per segment with its boundary times and
/// its own error, i.e. the 1 ms reference against the fitted segments.
fn curve_report(fit: &CurveFit, samples: &[f64]) -> Value {
  let sample = fit.sample_error(samples);

  json!({
    "reference": "cubic-bezier(0.22, 1.0, 0.36, 1.0), port of packages/wm/src/animation/bezier.rs",
    "duration_ms": fit.duration.as_secs_f64() * 1000.0,
    "reference_samples": samples.len(),
    "reference_progress": samples,
    "slide_distance_px": fit.slide_distance_px,
    "target_error_px": curve::TARGET_ERROR_PX,
    "segment_count": fit.segments.len(),
    "segment_cap": curve::MAX_SEGMENTS,
    "cap_reached": fit.cap_reached,
    "met_target": fit.met_target,
    "max_error_progress": fit.max_error,
    "max_error_px": fit.max_error_px(),
    "max_error_first_150ms_progress": fit.max_error_first_150_ms,
    "max_error_first_150ms_px": fit.max_error_first_150_ms_px(),
    "max_boundary_jump_progress": fit.max_boundary_jump,
    "worst_1ms_sample": sample.map(|sample| json!({
      "at_ms": sample.at_ms,
      "reference": sample.reference,
      "fitted": sample.fitted,
      "error_progress": sample.error,
      "error_px": sample.error_px,
    })),
    "segments": fit.segments.iter().map(|fitted| json!({
      "begin_ms": fitted.segment.begin_s * 1000.0,
      "end_ms": fitted.end_s * 1000.0,
      "c0": f64::from(fitted.segment.c0),
      "c1": f64::from(fitted.segment.c1),
      "c2": f64::from(fitted.segment.c2),
      "c3": f64::from(fitted.segment.c3),
      "max_error_progress": fitted.max_error,
      "max_error_px": fitted.max_error_px,
      "max_error_at_ms": fitted.max_error_at_s * 1000.0,
    })).collect::<Vec<_>>(),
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

  #[test]
  fn slide_matches_the_production_geometry() {
    let slide = Slide::new(1920, SLIDE_MARGIN_PX);

    assert_eq!(slide.distance(), 1984);
    assert_eq!(slide.offsets(0.0), (0, 1984));
    assert_eq!(slide.offsets(1.0), (-1984, 0));
    assert_eq!(
      slide.offsets(0.5),
      slide_offsets(
        0,
        1920,
        SLIDE_MARGIN_PX,
        0.5,
        SlideDirection::Forward
      )
    );
  }

  #[test]
  fn slide_degrades_without_a_monitor() {
    let slide = Slide::new(0, 0);

    assert_eq!(slide.distance(), 0);
    assert_eq!(slide.offsets(0.5), (0, 0));
  }

  #[test]
  fn commit_ledger_counts_categories_separately() {
    let mut counts = CommitCounts::default();
    counts.record(CommitKind::Setup);
    counts.record(CommitKind::Setup);
    counts.record(CommitKind::WorkerTick);
    counts.record(CommitKind::TimelineStart);
    counts.record(CommitKind::Cancellation);
    counts.record(CommitKind::Teardown);

    assert_eq!(counts.setup, 2);
    assert_eq!(counts.worker_ticks, 1);
    assert_eq!(counts.timeline_start, 1);
    assert_eq!(counts.cancellation, 1);
    assert_eq!(counts.teardown, 1);
    assert_eq!(counts.total(), 6);

    let value = counts.json();
    assert_eq!(value["worker_ticks"], 1);
    assert_eq!(value["total"], 6);
  }

  #[test]
  fn pace_prefers_the_compositor_clock_only_when_it_waits() {
    let healthy = ClockBaseline {
      waits_ms: vec![16.6, 16.7, 16.6],
      failures: 0,
    };
    let stalled = ClockBaseline {
      waits_ms: vec![16.6, 255.0, 16.6],
      failures: 0,
    };
    let immediate = ClockBaseline {
      waits_ms: vec![0.0, 0.0, 0.0],
      failures: 0,
    };

    // The compositor clock wins when it really waits.
    assert_eq!(
      choose_pace(&stalled, &healthy, Some(60.0)),
      FrameClock::Compositor
    );
    // A clock that returns immediately cannot pace.
    assert_eq!(
      choose_pace(&healthy, &immediate, Some(60.0)),
      FrameClock::DwmFlush
    );
    // Neither waits: fall back to the refresh period.
    let pace = choose_pace(&stalled, &immediate, Some(60.0));
    assert_eq!(pace.name(), "qpc_refresh");
    assert!(pace.period_ms().is_some_and(|period| period > 16.0));
  }

  #[test]
  fn clock_baseline_reports_its_waits() {
    let baseline = ClockBaseline {
      waits_ms: vec![16.0, 17.0, 16.5],
      failures: 1,
    };

    assert_eq!(baseline.min(), Some(16.0));
    assert_eq!(baseline.max(), Some(17.0));

    let value = baseline.json();
    assert_eq!(value["n"], 3);
    assert_eq!(value["failures"], 1);
    assert_eq!(value["median_ms"], 16.5);
  }

  #[test]
  fn curve_report_describes_the_fitted_segments() {
    let duration = Duration::from_millis(500);
    let samples = curve::glide_progress_samples(duration).unwrap();
    let fit = CurveFit::fit(duration, 1984.0).unwrap();
    let report = curve_report(&fit, &samples);

    assert_eq!(report["met_target"], true);
    assert_eq!(report["segment_count"], fit.segments.len());
    assert_eq!(report["reference_samples"], 501);
    assert_eq!(
      report["reference_progress"].as_array().unwrap().len(),
      501
    );
    assert!(report["max_error_px"].as_f64().unwrap() <= 1.0);
    assert!(report["max_error_first_150ms_px"].as_f64().unwrap() <= 1.0);
    assert!(report["worst_1ms_sample"].is_object());

    let segments = report["segments"].as_array().unwrap();
    assert_eq!(segments.len(), fit.segments.len());
    assert_eq!(segments[0]["begin_ms"], 0.0);
    assert_eq!(segments.last().unwrap()["end_ms"], 500.0);
  }

  #[test]
  fn pose_markers_follow_the_visual_offsets() {
    let slide = Slide::new(1920, SLIDE_MARGIN_PX);
    let area = RECT {
      left: 0,
      top: 0,
      right: 1280,
      bottom: 720,
    };

    // At the start pose only the outgoing workspace markers are visible,
    // at their content positions.
    let start = visible_markers(slide.offsets(0.0), area);
    assert!(!start.is_empty());
    assert!(start.iter().all(|(workspace, _, _)| *workspace == 1));
    assert_eq!(start[0].2, (MARKER_CENTERS_X[0], MARKER_CENTER_Y));

    // Mid-slide both workspace strips are visible.
    let mid = visible_markers(slide.offsets(0.5), area);
    let workspaces: Vec<u32> =
      mid.iter().map(|(workspace, _, _)| *workspace).collect();
    assert!(workspaces.contains(&1));
    assert!(workspaces.contains(&2));

    // At the end pose only the incoming workspace is left.
    let end = visible_markers(slide.offsets(1.0), area);
    assert!(end.iter().all(|(workspace, _, _)| *workspace == 2));
  }

  #[test]
  fn workspace_image_is_painted() {
    let width = 1200_u32;
    let height = 600_u32;
    let image = render_workspace_image(1, width, height).unwrap();

    let pixel = |x: u32, y: u32| {
      let index = ((y * width + x) * 4) as usize;
      (
        image.pixels[index],
        image.pixels[index + 1],
        image.pixels[index + 2],
        image.pixels[index + 3],
      )
    };

    // The marker block is solid phase color with opaque alpha (BGRA).
    let marker = pixel(MARKER_CENTERS_X[0] as u32, MARKER_CENTER_Y as u32);
    let expected = fixtures::phase_rgb(0);
    assert_eq!(marker, (expected.2, expected.1, expected.0, 255));

    // Checkerboard squares alternate, so some pixels are light.
    let light = (0..height)
      .flat_map(|y| (0..width).map(move |x| (x, y)))
      .filter(|(x, y)| {
        let (b, g, r, a) = pixel(*x, *y);
        a == 255 && b > 200 && g > 200 && r > 200
      })
      .count();
    assert!(light > 0, "the fixture painting left no light pixels");
  }

  #[test]
  fn arm_rows_carry_their_measurements() {
    let mut trace = ArmTrace::new("worker");
    trace.ticks = 2;
    trace.submits_ms = vec![0.1, 0.2];
    trace.intervals_ms = vec![16.0, 17.0];
    trace.duplicate_frames = 1;
    trace.first_submit_ms = Some(0.5);
    trace.motion_end_ms = 500.0;

    let row = trace.row(3, trace.outcome());

    assert_eq!(row.switch_id, 3);
    assert_eq!(row.requested_backend, Backend::C0);
    assert_eq!(row.actual_backend, Backend::C0);
    assert_eq!(row.window_count, 2);
    assert_eq!(row.first_submit_ms, Some(0.5));
    assert_eq!(row.motion_end_ms, Some(500.0));
    assert_eq!(row.max_gap_ms, Some(17.0));
    assert_eq!(row.duplicate_frames, Some(1));
    assert_eq!(row.outcome, Some(Outcome::Completed));
  }

  #[test]
  fn timeline_row_has_no_per_tick_samples() {
    let mut trace = ArmTrace::new("timeline");
    trace.submits_ms = vec![0.3];
    trace.first_submit_ms = Some(0.3);
    trace.motion_end_ms = 500.0;

    let row = trace.row(2, trace.outcome());

    assert_eq!(row.max_gap_ms, None);
    assert_eq!(row.duplicate_frames, None);
    assert_eq!(row.outcome, Some(Outcome::Completed));
  }
}
