//! Scenario runners: compatibility matrix, handoff flash and group
//! benchmark.
//!
//! Every measurement in this module works on captured screen pixels.
//! Window handles, API results and worker ticks are recorded alongside,
//! but never substitute for a visible pixel check.

use std::{
  fs,
  path::Path,
  thread,
  time::{Duration, Instant},
};

use dcomp_probe::{
  capture::{capture, Frame},
  compose::Composition,
  shell_view::{dwm_cloaked_flags, ShellViews},
  CubicBezier, MARKER_RECT, PATCH_RECT, SRC_H, SRC_W, WM_PROBE_HIDE,
  WM_PROBE_SHOW,
};
use serde_json::{json, Value};
use windows::{
  Win32::{
    Foundation::{BOOL, HWND, LPARAM, RECT, WPARAM},
    Graphics::Dwm::{
      DwmFlush, DwmRegisterThumbnail, DwmUnregisterThumbnail,
      DwmUpdateThumbnailProperties, DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY,
      DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE, DWM_TNP_VISIBLE,
    },
    UI::WindowsAndMessaging::{DestroyWindow, PostMessageW},
  },
};

use crate::{
  helper::{Helper, HelperKind, SourceSpec},
  metrics::{cpu_seconds, round, summarize, Qpc},
  probe_windows,
};

/// Test area of the matrix and handoff scenarios on the primary monitor.
pub const AREA: RECT = RECT {
  left: 80,
  top: 80,
  right: 720,
  bottom: 500,
};

/// Test area of the group benchmark.
pub const GROUP_AREA: RECT = RECT {
  left: 40,
  top: 40,
  right: 1000,
  bottom: 600,
};

/// Left edge of the source window, `AREA.left + 120`.
const SOURCE_X: i32 = 200;

/// Top edge of the source window, `AREA.top + 60`.
const SOURCE_Y: i32 = 140;

/// Offset of the source inside the overlay.
const SOURCE_OFF_X: i32 = 120;
const SOURCE_OFF_Y: i32 = 60;

/// Sample points relative to the overlay's top-left corner.
const PATCH_AT: (i32, i32) = (
  SOURCE_OFF_X + PATCH_RECT.0 + PATCH_RECT.2 / 2,
  SOURCE_OFF_Y + PATCH_RECT.1 + PATCH_RECT.3 / 2,
);
const MARKER_AT: (i32, i32) = (
  SOURCE_OFF_X + MARKER_RECT.0 + MARKER_RECT.2 / 2,
  SOURCE_OFF_Y + MARKER_RECT.1 + MARKER_RECT.3 / 2,
);
const CORNER_AT: (i32, i32) = (
  SOURCE_OFF_X + SRC_W - 36 + 12,
  SOURCE_OFF_Y + SRC_H - 36 + 12,
);const EXTERIOR_AT: (i32, i32) = (20, 20);
const SOURCE_CORNER_AT: (i32, i32) = (SOURCE_OFF_X + 4, SOURCE_OFF_Y + 4);
const SOURCE_EDGE_AT: (i32, i32) = (SOURCE_OFF_X + 2, SOURCE_OFF_Y + 120);

/// An RGB color as floating point channels.
type Rgb = (f64, f64, f64);

/// One captured instant of the test area.
struct SeriesSample {
  at_ms: f64,
  patch: Option<Rgb>,
  marker: Option<Rgb>,
}

/// Prints a progress marker to stderr.
fn stage(text: &str) {
  eprintln!("[stage] {text}");
}

/// Runs the compatibility matrix.
#[must_use]
pub fn run_matrix(shell: &ShellViews) -> Value {
  match matrix_impl(shell) {
    Ok(value) => value,
    Err(err) => json!({ "error": err }),
  }
}

fn matrix_impl(shell: &ShellViews) -> Result<Value, String> {
  stage("create backdrop");
  let backdrop = probe_windows::create_backdrop(AREA)?;
  stage("create overlay");
  let overlay = probe_windows::create_overlay(AREA)?;
  probe_windows::raise_overlay(overlay);

  // Pure backdrop reference with no source and no overlay content.
  probe_windows::set_visible(overlay, false);
  probe_windows::pump_for(Duration::from_millis(250));
  stage("capture backdrop");
  let background_frame = capture(AREA)?;
  let background = sample(&background_frame, PATCH_AT)
    .ok_or_else(|| "could not sample the backdrop".to_string())?;

  let mut cases = Vec::new();
  for case in [
    MatrixCase::SameProcessChild,
    MatrixCase::SameProcessTopLevel,
    MatrixCase::ForeignLayered70,
    MatrixCase::ForeignPerPixel,
    MatrixCase::ForeignPlain,
  ] {
    stage(case.name());
    cases.push(run_matrix_case(case, backdrop, overlay, shell, background));
  }

  probe_windows::set_visible(overlay, false);
  probe_windows::set_visible(backdrop, false);

  Ok(json!({
    "area": rect_json(AREA),
    "backdrop_patch": rgb_json(background),
    "cases": cases,
  }))
}

/// The five source fixtures of the compatibility matrix.
#[derive(Clone, Copy, Debug)]
enum MatrixCase {
  SameProcessChild,
  SameProcessTopLevel,
  ForeignLayered70,
  ForeignPerPixel,
  ForeignPlain,
}

impl MatrixCase {
  const fn name(self) -> &'static str {
    match self {
      Self::SameProcessChild => "same_process_layered_child",
      Self::SameProcessTopLevel => "same_process_layered_toplevel",
      Self::ForeignLayered70 => "foreign_layered_top_70",
      Self::ForeignPerPixel => "foreign_per_pixel_alpha",
      Self::ForeignPlain => "foreign_plain_top",
    }
  }

  const fn helper_kind(self) -> HelperKind {
    match self {
      Self::ForeignPerPixel => HelperKind::PerPixel,
      Self::ForeignPlain => HelperKind::Plain,
      Self::SameProcessChild
      | Self::SameProcessTopLevel
      | Self::ForeignLayered70 => HelperKind::Layered70,
    }
  }
}

/// Runs one matrix case and records its result.
fn run_matrix_case(
  case: MatrixCase,
  backdrop: HWND,
  overlay: HWND,
  shell: &ShellViews,
  background: Rgb,
) -> Value {
  match matrix_case_impl(case, backdrop, overlay, shell, background) {
    Ok(value) => value,
    Err(err) => {
      eprintln!("[case error] {}: {err}", case.name());
      json!({ "case": case.name(), "error": err })
    }
  }
}

fn matrix_case_impl(
  case: MatrixCase,
  backdrop: HWND,
  overlay: HWND,
  shell: &ShellViews,
  background: Rgb,
) -> Result<Value, String> {
  let fixture = match case {
    MatrixCase::SameProcessChild => Fixture::Owned(
      probe_windows::create_layered_child(
        backdrop,
        RECT {
          left: SOURCE_OFF_X,
          top: SOURCE_OFF_Y,
          right: SOURCE_OFF_X + SRC_W,
          bottom: SOURCE_OFF_Y + SRC_H,
        },
      )?,
    ),
    MatrixCase::SameProcessTopLevel => Fixture::Owned(
      probe_windows::create_layered_toplevel(
        backdrop,
        RECT {
          left: SOURCE_X,
          top: SOURCE_Y,
          right: SOURCE_X + SRC_W,
          bottom: SOURCE_Y + SRC_H,
        },
      )?,
    ),
    _ => Fixture::Helper(Helper::spawn(SourceSpec {
      kind: case.helper_kind(),
      count: 1,
      x: SOURCE_X,
      y: SOURCE_Y,
      width: SRC_W,
      height: SRC_H,
    })?),
  };
  let source = fixture.source();
  stage(&format!("{}: fixture {:?}", case.name(), source));

  // Native appearance over the backdrop, without the overlay.
  probe_windows::set_visible(overlay, false);
  stage("pump before native capture");
  probe_windows::pump_for(Duration::from_millis(200));
  stage("native capture");
  let native_frame = capture(AREA)?;
  stage("native captured");
  let native = sample(&native_frame, PATCH_AT)
    .ok_or_else(|| "could not sample the native patch".to_string())?;
  stage("show overlay");
  probe_windows::set_visible(overlay, true);
  stage("raise overlay");
  probe_windows::raise_overlay(overlay);
  stage("pump after show");
  probe_windows::pump_for(Duration::from_millis(120));
  stage("overlay shown");

  stage("create composition");
  let composition = Composition::new(overlay)
    .map_err(|err| format!("DirectComposition device: {err}"))?;

  stage("acquire surface");
  let surface = match composition.surface_from_hwnd(source) {
    Ok(surface) => surface,
    Err(err) => {
      return Ok(json!({
        "case": case.name(),
        "native_patch": rgb_json(native),
        "acquire": format!("{err}"),
        "note": "CreateSurfaceFromHwnd failed; no visual was attached.",
      }));
    }
  };

  let visible = (|| -> Result<Value, String> {
    let visual = composition
      .visual()
      .map_err(|err| format!("CreateVisual: {err}"))?;
    composition
      .set_content(&visual, &surface)
      .map_err(|err| format!("SetContent: {err}"))?;
    composition
      .set_offset(&visual, SOURCE_OFF_X as f32, SOURCE_OFF_Y as f32)
      .map_err(|err| format!("SetOffset: {err}"))?;
    composition
      .add_child(composition.root(), &visual, None)
      .map_err(|err| format!("AddVisual: {err}"))?;
    composition
      .commit()
      .map_err(|err| format!("Commit: {err}"))?;
    stage("wait frame");
    wait_frame();
    stage("frame done");

    probe_windows::pump_for(Duration::from_millis(200));
    stage("visible capture");
    let frame = capture(AREA)?;
    let patch = sample(&frame, PATCH_AT);
    let corner_marker = sample(&frame, CORNER_AT);
    let exterior = sample(&frame, EXTERIOR_AT);
    let corner = sample(&frame, SOURCE_CORNER_AT);
    let edge = sample(&frame, SOURCE_EDGE_AT);
    let series = capture_series(AREA, Duration::from_millis(700));

    Ok(json!({
      "patch": patch.map(rgb_json),
      "alpha_class": patch.map(|p| classify_alpha(p, native, background)),
      "patch_over_background": patch.map(|p| source_over(p, background)),
      "marker_distinct": distinct_count(&series_marker(&series), 25.0),
      "corner_marker": corner_marker.map(rgb_json),
      "exterior": exterior.map(rgb_json),
      "exterior_matches_backdrop": exterior.is_some_and(|e| distance(e, background) < 8.0),
      "corner": corner.map(rgb_json),
      "edge": edge.map(rgb_json),
      "corner_matches_backdrop": corner.is_some_and(|c| distance(c, background) < 8.0),
    }))
  })();

  // Owner hide: `ShowWindow(SW_HIDE)` from the owning process.
  stage("owner hide");
  fixture.set_visible(false);
  probe_windows::pump_for(Duration::from_millis(150));
  let owner_hidden = summarize_series(
    &capture_series(AREA, Duration::from_millis(900)),
    background,
    native,
  );

  // Owner show: reveals the native window under the still-present proxy.
  stage("owner show");
  fixture.set_visible(true);
  let owner_revealed = summarize_series(
    &capture_series(AREA, Duration::from_millis(500)),
    background,
    native,
  );

  // Shell cloak, the production hide path.
  stage("shell cloak");
  let cloak_set = shell.set_cloak(source, true).err();
  probe_windows::pump_for(Duration::from_millis(150));
  let cloak_flags = dwm_cloaked_flags(source);
  let shell_cloaked = summarize_series(
    &capture_series(AREA, Duration::from_millis(900)),
    background,
    native,
  );
  stage("shell uncloak");
  let uncloak = shell.set_cloak(source, false);
  probe_windows::pump_for(Duration::from_millis(150));
  let uncloaked_frame = capture(AREA)?;
  let uncloaked_patch = sample(&uncloaked_frame, PATCH_AT);

  // Is the proxy alive after the cloak cycle? With the source hidden
  // again, anything visible in the patch can only come from the surface.
  fixture.set_visible(false);
  probe_windows::pump_for(Duration::from_millis(150));
  let after_cycle_hidden = summarize_series(
    &capture_series(AREA, Duration::from_millis(300)),
    background,
    native,
  );
  fixture.set_visible(true);

  stage("cleanup");
  let _ = composition.clear();
  drop(composition);

  Ok(json!({
    "case": case.name(),
    "native_patch": rgb_json(native),
    "acquire": "S_OK",
    "visible": visible?,
    "owner_hidden": owner_hidden,
    "owner_revealed": owner_revealed,
    "shell_cloak": {
      "set_error": cloak_set,
      "dwm_cloaked_flags": cloak_flags,
      "series": shell_cloaked,
    },
    "shell_uncloak": {
      "error": uncloak.err(),
      "patch": uncloaked_patch.map(rgb_json),
    },
    "surface_after_cycle_source_hidden": after_cycle_hidden,
  }))
}

/// A source window plus the way its owner shows and hides it.
enum Fixture {
  Helper(Helper),
  Owned(HWND),
}

impl Fixture {
  /// Handle of the source window.
  fn source(&self) -> HWND {
    match self {
      Self::Helper(helper) => helper.windows()[0],
      Self::Owned(window) => *window,
    }
  }

  /// Shows or hides the source window from its owner.
  fn set_visible(&self, visible: bool) {
    match self {
      Self::Helper(helper) => helper.send(if visible {
        WM_PROBE_SHOW
      } else {
        WM_PROBE_HIDE
      }),
      Self::Owned(window) => {
        // SAFETY: The window is owned by this process.
        unsafe {
          let _ = PostMessageW(
            *window,
            probe_windows::WM_CHILD_HIDE,
            WPARAM(usize::from(!visible)),
            LPARAM(0),
          );
        }
      }
    }
  }
}

impl Drop for Fixture {
  fn drop(&mut self) {
    if let Self::Owned(window) = self {
      // SAFETY: The window belongs to this process.
      unsafe {
        let _ = DestroyWindow(*window);
      }
    }
  }
}

/// Runs a shell-view diagnostic over probe, foreground and helper windows.
#[must_use]
pub fn run_diag(shell: &ShellViews) -> Value {
  match diag_impl(shell) {
    Ok(value) => value,
    Err(err) => json!({ "error": err }),
  }
}

fn diag_impl(shell: &ShellViews) -> Result<Value, String> {
  let backdrop = probe_windows::create_backdrop(AREA)?;
  let helper = Helper::spawn(SourceSpec {
    kind: HelperKind::Layered70,
    count: 1,
    x: SOURCE_X,
    y: SOURCE_Y,
    width: SRC_W,
    height: SRC_H,
  })?;
  let source = helper.windows()[0];

  let overlay = probe_windows::create_overlay(AREA)?;
  probe_windows::raise_overlay(overlay);
  let composition = Composition::new(overlay)
    .map_err(|err| format!("DirectComposition device: {err}"))?;

  // SAFETY: `GetForegroundWindow` has no preconditions.
  let foreground =
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };

  let mut rows = Vec::new();
  for (name, window) in [
    ("probe_backdrop", backdrop),
    ("probe_foreground", foreground),
    ("helper_source", source),
  ] {
    let started = Instant::now();
    let mut outcome = String::new();
    loop {
      match shell.has_view(window) {
        Ok(true) => {
          outcome = format!(
            "present after {}ms",
            started.elapsed().as_millis()
          );
          break;
        }
        Ok(false) => outcome = "missing".to_string(),
        Err(err) => outcome = err,
      }

      if started.elapsed() > Duration::from_millis(2000) {
        break;
      }
      thread::sleep(Duration::from_millis(50));
      probe_windows::pump_messages();
    }

    let surface = match composition.surface_from_hwnd(window) {
      Ok(_) => "S_OK".to_string(),
      Err(err) => err.to_string(),
    };

    rows.push(json!({
      "name": name,
      "hwnd": window.0,
      "view": outcome,
      "surface": surface,
    }));
  }

  Ok(json!({ "rows": rows }))
}

/// Runs the handoff flash experiment.
///
/// The source is hidden and revealed by its owner (`ShowWindow`). The
/// production shell cloak is not applied here: the unsigned probe has no
/// shell application view for foreign windows.
#[must_use]
pub fn run_handoff() -> Value {
  match handoff_impl() {
    Ok(value) => value,
    Err(err) => json!({ "error": err }),
  }
}

fn handoff_impl() -> Result<Value, String> {
  let _backdrop = probe_windows::create_backdrop(AREA)?;
  let helper = Helper::spawn(SourceSpec {
    kind: HelperKind::Layered70,
    count: 1,
    x: SOURCE_X,
    y: SOURCE_Y,
    width: SRC_W,
    height: SRC_H,
  })?;
  let source = helper.windows()[0];

  let thumbnail_overlay = probe_windows::create_overlay(AREA)?;
  probe_windows::raise_overlay(thumbnail_overlay);

  // SAFETY: Both handles are valid windows.
  let thumbnail = unsafe { DwmRegisterThumbnail(thumbnail_overlay, source) }
    .map_err(|err| format!("DwmRegisterThumbnail: {err}"))?;

  let source_rect = RECT {
    left: 0,
    top: 0,
    right: SRC_W,
    bottom: SRC_H,
  };
  let destination = RECT {
    left: SOURCE_OFF_X,
    top: SOURCE_OFF_Y,
    right: SOURCE_OFF_X + SRC_W,
    bottom: SOURCE_OFF_Y + SRC_H,
  };

  let patch_area = RECT {
    left: AREA.left + PATCH_AT.0 - 20,
    top: AREA.top + PATCH_AT.1 - 20,
    right: AREA.left + PATCH_AT.0 + 20,
    bottom: AREA.top + PATCH_AT.1 + 20,
  };

  let mut result = json!({});

  // Static arms.
  set_thumbnail(thumbnail, destination, source_rect, 255, false)?;
  probe_windows::pump_for(Duration::from_millis(250));
  let native = measure_patch(patch_area, Duration::from_millis(300))?;
  let _ = save_area("handoff-native.bmp");

  helper.send(WM_PROBE_HIDE);
  set_thumbnail(thumbnail, destination, source_rect, 255, true)?;
  probe_windows::pump_for(Duration::from_millis(250));
  let thumb_only = measure_patch(patch_area, Duration::from_millis(300))?;
  let _ = save_area("handoff-thumb-only.bmp");

  helper.send(WM_PROBE_SHOW);
  probe_windows::pump_for(Duration::from_millis(250));
  let overlap = measure_patch(patch_area, Duration::from_millis(300))?;
  let _ = save_area("handoff-overlap.bmp");

  result["static"] = json!({
    "native": rgb_json(native),
    "thumb_only": rgb_json(thumb_only),
    "overlap": rgb_json(overlap),
    "overlap_luma_minus_native": round(luma(overlap) - luma(native)),
  });

  // Dynamic reveal arms with different retention intervals.
  let mut arms = Vec::new();
  for (name, retention_ms) in [
    ("extra_0_frames", 0.0),
    ("extra_1_frame", 16.7),
    ("extra_2_frames", 33.4),
  ] {
    let arm = reveal_arm(
      &helper,
      thumbnail,
      destination,
      source_rect,
      patch_area,
      retention_ms,
      native,
    )?;
    arms.push(json!({ "name": name, "retention_ms": retention_ms, "measurement": arm }));
  }
  result["reveal_arms"] = Value::Array(arms);

  set_thumbnail(thumbnail, destination, source_rect, 255, false)?;
  // SAFETY: The thumbnail ID is valid and DWM releases it.
  let _ = unsafe { DwmUnregisterThumbnail(thumbnail) };
  probe_windows::set_visible(thumbnail_overlay, false);

  Ok(result)
}

/// Reveals a hidden source and records the patch brightness while the
/// thumbnail is retained for `retention_ms` after the reveal.
#[allow(clippy::too_many_arguments)]
fn reveal_arm(
  helper: &Helper,
  thumbnail: isize,
  destination: RECT,
  source_rect: RECT,
  patch_area: RECT,
  retention_ms: f64,
  native: Rgb,
) -> Result<Value, String> {
  helper.send(WM_PROBE_HIDE);
  set_thumbnail(thumbnail, destination, source_rect, 255, true)?;
  probe_windows::pump_for(Duration::from_millis(300));

  let baseline = measure_patch(patch_area, Duration::from_millis(100))?;

  helper.send(WM_PROBE_SHOW);
  let start = Instant::now();

  let mut samples: Vec<(f64, Rgb)> = Vec::new();
  let mut revealed_at: Option<f64> = None;
  let mut hidden_at: Option<f64> = None;

  while start.elapsed() < Duration::from_millis(400) {
    probe_windows::pump_messages();
    let now = start.elapsed().as_secs_f64() * 1000.0;

    if revealed_at.is_none() {
      revealed_at = Some(now);
    }

    if let Some(reveal) = revealed_at {
      if hidden_at.is_none() && now - reveal >= retention_ms {
        set_thumbnail(thumbnail, destination, source_rect, 255, false)?;
        hidden_at = Some(now);
      }
    }

    if let Ok(frame) = capture(patch_area) {
      if let Some(color) = frame.average_around(
        frame.width / 2,
        frame.height / 2,
        frame.width.min(frame.height),
      ) {
        samples.push((now, color));
      }
    }
  }

  let peak = samples
    .iter()
    .map(|(_, color)| luma(*color))
    .fold(f64::MIN, f64::max);
  let trough = samples
    .iter()
    .map(|(_, color)| luma(*color))
    .fold(f64::MAX, f64::min);

  // Distance from the native steady state is the meaningful flash metric:
  // the overlap frame is opaque content, which can be darker or brighter
  // than the 70% native blend.
  let max_distance = samples
    .iter()
    .map(|(_, color)| distance(*color, native))
    .fold(0.0, f64::max);
  let mut off_native_start: Option<f64> = None;
  let mut off_native_duration = 0.0;
  let mut previous_at = 0.0;
  for (at, color) in &samples {
    if distance(*color, native) > 10.0 {
      if off_native_start.is_none() {
        off_native_start = Some(*at);
      }
      off_native_duration += at - previous_at;
    }
    previous_at = *at;
  }

  Ok(json!({
    "baseline": rgb_json(baseline),
    "native": rgb_json(native),
    "revealed_at_ms": revealed_at.map(round),
    "thumbnail_hidden_at_ms": hidden_at.map(round),
    "samples": samples.len(),
    "peak_luma": round(peak),
    "trough_luma": round(trough),
    "max_distance_from_native": round(max_distance),
    "ms_off_native": round(off_native_duration),
    "off_native_start_ms": off_native_start.map(round),
  }))
}

/// Updates a thumbnail's destination, source, opacity and visibility.
fn set_thumbnail(
  thumbnail: isize,
  destination: RECT,
  source: RECT,
  opacity: u8,
  visible: bool,
) -> Result<(), String> {
  let properties = DWM_THUMBNAIL_PROPERTIES {
    dwFlags: DWM_TNP_RECTDESTINATION
      | DWM_TNP_RECTSOURCE
      | DWM_TNP_OPACITY
      | DWM_TNP_VISIBLE,
    rcDestination: destination,
    rcSource: source,
    opacity,
    fVisible: BOOL::from(visible),
    fSourceClientAreaOnly: BOOL::from(false),
  };

  // SAFETY: `properties` is a fully initialized struct that outlives the
  // call, and the thumbnail ID was returned by DWM.
  unsafe { DwmUpdateThumbnailProperties(thumbnail, &raw const properties) }
    .map_err(|err| format!("DwmUpdateThumbnailProperties: {err}"))
}

/// Runs the parent-visual group benchmark.
#[must_use]
pub fn run_group(out_dir: &Path) -> Value {
  match group_impl(out_dir) {
    Ok(value) => value,
    Err(err) => json!({ "error": err }),
  }
}

/// Number of windows in the group benchmark (4 + 4).
const GROUP_WINDOWS: usize = 8;

/// Duration of one simulated workspace switch.
const SWITCH_MS: f64 = 500.0;

/// Warm-up switches discarded before measuring.
const WARMUPS: usize = 5;

/// Measured switches per arm.
const MEASURED: usize = 30;

fn group_impl(out_dir: &Path) -> Result<Value, String> {
  fs::create_dir_all(out_dir)
    .map_err(|err| format!("create results dir: {err}"))?;

  let clock = Qpc::new()?;

  // Sources owned by the probe: this build rejects composition surfaces for
  // windows of other processes, so the benchmark uses in-process windows.
  let mut sources = Vec::new();
  for index in 0..GROUP_WINDOWS {
    let column = (index % 4) as i32;
    let row = (index / 4) as i32;
    let rect = RECT {
      left: 60 + column * 226,
      top: 60 + row * 166,
      right: 60 + column * 226 + 210,
      bottom: 60 + row * 166 + 150,
    };
    match probe_windows::create_layered_toplevel(HWND::default(), rect) {
      Ok(window) => sources.push(window),
      Err(err) => return Err(format!("create source {index}: {err}")),
    }
  }

  let dcomp = arm_json(run_group_dcomp(&sources, &clock, out_dir));
  let dwm = arm_json(run_group_dwm(&sources, &clock, out_dir));

  for window in &sources {
    // SAFETY: The windows belong to this process.
    unsafe {
      let _ = DestroyWindow(*window);
    }
  }

  Ok(json!({
    "windows": GROUP_WINDOWS,
    "switch_ms": SWITCH_MS,
    "warmups": WARMUPS,
    "measured_switches": MEASURED,
    "curve": [0.22, 1.0, 0.36, 1.0],
    "dcomp_parent_visual": dcomp,
    "dwm_thumbnails": dwm,
  }))
}

/// Converts an arm result into a JSON value.
fn arm_json(result: Result<Value, String>) -> Value {
  match result {
    Ok(value) => value,
    Err(err) => json!({ "error": err }),
  }
}

/// Group statistics of one arm.
#[derive(Default)]
struct SwitchStats {
  intervals_ms: Vec<f64>,
  submits_ms: Vec<f64>,
  flushes_ms: Vec<f64>,
  cpu_ms: Vec<f64>,
  ticks: Vec<usize>,
}

impl SwitchStats {
  /// Aggregates the collected switches.
  fn summary(&self, extra: Value) -> Value {
    let mut base = json!({
      "switches": self.cpu_ms.len(),
      "ticks_per_switch": summarize(&self.ticks.iter().map(|t| *t as f64).collect::<Vec<_>>()),
      "interval_ms": summarize(&self.intervals_ms),
      "submit_ms": summarize(&self.submits_ms),
      "flush_ms": summarize(&self.flushes_ms),
      "cpu_ms_per_switch": summarize(&self.cpu_ms),
    });

    if let (Value::Object(base), Value::Object(extra)) = (&mut base, extra) {
      base.extend(extra);
    }

    base
  }
}

/// Grid slot of a window inside its workspace.
fn slot(index: usize) -> (i32, i32) {
  ((index % 2) as i32 * 220 + 8, (index / 2) as i32 * 160 + 8)
}

/// Width of one workspace, including the gap between slots.
const WORKSPACE_WIDTH: f32 = 456.0;

/// Runs the DirectComposition arm of the group benchmark.
fn run_group_dcomp(
  windows: &[HWND],
  clock: &Qpc,
  out_dir: &Path,
) -> Result<Value, String> {
  let overlay = probe_windows::create_overlay(GROUP_AREA)?;
  probe_windows::raise_overlay(overlay);
  let composition = Composition::new(overlay)
    .map_err(|err| format!("DirectComposition device: {err}"))?;

  let workspace_a = composition
    .visual()
    .map_err(|err| format!("CreateVisual(A): {err}"))?;
  let workspace_b = composition
    .visual()
    .map_err(|err| format!("CreateVisual(B): {err}"))?;
  composition
    .add_child(composition.root(), &workspace_a, None)
    .map_err(|err| format!("AddVisual(A): {err}"))?;
  composition
    .add_child(composition.root(), &workspace_b, Some(&workspace_a))
    .map_err(|err| format!("AddVisual(B): {err}"))?;

  // Keep the surfaces alive for the whole arm.
  let mut _surfaces = Vec::new();
  for index in 0..GROUP_WINDOWS {
    let surface = composition
      .surface_from_hwnd(windows[index])
      .map_err(|err| format!("CreateSurfaceFromHwnd({index}): {err}"))?;
    let visual = composition
      .visual()
      .map_err(|err| format!("CreateVisual({index}): {err}"))?;
    composition
      .set_content(&visual, &surface)
      .map_err(|err| format!("SetContent({index}): {err}"))?;
    let (x, y) = slot(index);
    composition
      .set_offset(&visual, x as f32, y as f32)
      .map_err(|err| format!("SetOffset({index}): {err}"))?;
    let parent = if index < GROUP_WINDOWS / 2 {
      &workspace_a
    } else {
      &workspace_b
    };
    composition
      .add_child(parent, &visual, None)
      .map_err(|err| format!("AddVisual({index}): {err}"))?;
    _surfaces.push(surface);
  }
  composition
    .commit()
    .map_err(|err| format!("Commit(setup): {err}"))?;
  wait_frame();

  let curve = CubicBezier::glide_default();
  let mut stats = SwitchStats::default();

  for switch in 0..(WARMUPS + MEASURED) {
    let forward = switch % 2 == 0;
    let (a_from, b_from, a_to, b_to) = if forward {
      (0.0, WORKSPACE_WIDTH, -WORKSPACE_WIDTH, 0.0)
    } else {
      (-WORKSPACE_WIDTH, 0.0, 0.0, WORKSPACE_WIDTH)
    };

    composition
      .set_offset(&workspace_a, a_from, 0.0)
      .map_err(|err| format!("SetOffset(reset A): {err}"))?;
    composition
      .set_offset(&workspace_b, b_from, 0.0)
      .map_err(|err| format!("SetOffset(reset B): {err}"))?;
    composition
      .commit()
      .map_err(|err| format!("Commit(reset): {err}"))?;
    wait_frame();

    let start = clock.now();
    let cpu_start = cpu_seconds();
    let mut last_tick = start;
    let mut ticks = 0_usize;
    let mut snapshot_done = false;

    loop {
      let flush_start = clock.now();
      wait_frame();
      let tick_start = clock.now();
      let flush_done = tick_start;

      let elapsed = tick_start - start;
      if elapsed * 1000.0 >= SWITCH_MS {
        break;
      }

      let eased = curve.ease((elapsed * 1000.0 / SWITCH_MS).clamp(0.0, 1.0));
      let a = a_from as f64 + (a_to as f64 - a_from as f64) * eased;
      let b = b_from as f64 + (b_to as f64 - b_from as f64) * eased;

      composition
        .set_offset(&workspace_a, a as f32, 0.0)
        .map_err(|err| format!("SetOffset(A): {err}"))?;
      composition
        .set_offset(&workspace_b, b as f32, 0.0)
        .map_err(|err| format!("SetOffset(B): {err}"))?;
      composition
        .commit()
        .map_err(|err| format!("Commit(tick): {err}"))?;

      let submit_done = clock.now();
      ticks += 1;

      if switch >= WARMUPS {
        stats.intervals_ms.push((tick_start - last_tick) * 1000.0);
        stats.submits_ms.push((submit_done - tick_start) * 1000.0);
        stats.flushes_ms.push((flush_done - flush_start) * 1000.0);
      }
      last_tick = tick_start;

      if switch == WARMUPS && !snapshot_done && elapsed >= 0.15 {
        snapshot_done = true;
        save_snapshot(out_dir, "group-dcomp-150ms.bmp")?;
      }
    }

    if switch >= WARMUPS {
      stats.cpu_ms.push((cpu_seconds() - cpu_start) * 1000.0);
      stats.ticks.push(ticks);
    }
  }

  let _ = composition.clear();
  drop(composition);
  probe_windows::set_visible(overlay, false);

  Ok(stats.summary(json!({
    "updates_per_tick": 4, // two offsets, each written as X and Y
    "commits_per_tick": 1,
    "property_calls_per_tick": 4,
    "visuals": GROUP_WINDOWS,
    "parent_visuals": 2,
  })))
}

/// Runs the DWM thumbnail arm of the group benchmark.
fn run_group_dwm(
  windows: &[HWND],
  clock: &Qpc,
  out_dir: &Path,
) -> Result<Value, String> {
  let overlay = probe_windows::create_overlay(GROUP_AREA)?;
  probe_windows::raise_overlay(overlay);

  let mut thumbnails = Vec::new();
  for index in 0..GROUP_WINDOWS {
    // SAFETY: Both handles are valid windows.
    let thumbnail = unsafe { DwmRegisterThumbnail(overlay, windows[index]) }
      .map_err(|err| format!("DwmRegisterThumbnail({index}): {err}"))?;
    thumbnails.push(thumbnail);
  }

  let source_rect = RECT {
    left: 0,
    top: 0,
    right: 210,
    bottom: 150,
  };
  let curve = CubicBezier::glide_default();
  let mut stats = SwitchStats::default();

  for switch in 0..(WARMUPS + MEASURED) {
    let forward = switch % 2 == 0;
    let (a_from, b_from, a_to, b_to) = if forward {
      (0.0_f32, WORKSPACE_WIDTH, -WORKSPACE_WIDTH, 0.0)
    } else {
      (-WORKSPACE_WIDTH, 0.0, 0.0, WORKSPACE_WIDTH)
    };

    for (index, thumbnail) in thumbnails.iter().enumerate() {
      let (x, y) = slot(index);
      let parent = if index < GROUP_WINDOWS / 2 {
        a_from
      } else {
        b_from
      };
      set_thumbnail(
        *thumbnail,
        RECT {
          left: parent as i32 + x,
          top: y,
          right: parent as i32 + x + 210,
          bottom: y + 150,
        },
        source_rect,
        255,
        true,
      )?;
    }
    wait_frame();

    let start = clock.now();
    let cpu_start = cpu_seconds();
    let mut last_tick = start;
    let mut ticks = 0_usize;
    let mut snapshot_done = false;

    loop {
      let flush_start = clock.now();
      wait_frame();
      let tick_start = clock.now();
      let flush_done = tick_start;

      let elapsed = tick_start - start;
      if elapsed * 1000.0 >= SWITCH_MS {
        break;
      }

      let eased = curve.ease((elapsed * 1000.0 / SWITCH_MS).clamp(0.0, 1.0));
      let a = f64::from(a_from) + (f64::from(a_to) - f64::from(a_from)) * eased;
      let b = f64::from(b_from) + (f64::from(b_to) - f64::from(b_from)) * eased;

      for (index, thumbnail) in thumbnails.iter().enumerate() {
        let (x, y) = slot(index);
        let parent = if index < GROUP_WINDOWS / 2 { a } else { b };
        let left = parent as i32 + x;
        set_thumbnail(
          *thumbnail,
          RECT {
            left,
            top: y,
            right: left + 210,
            bottom: y + 150,
          },
          source_rect,
          255,
          true,
        )?;
      }

      let submit_done = clock.now();
      ticks += 1;

      if switch >= WARMUPS {
        stats.intervals_ms.push((tick_start - last_tick) * 1000.0);
        stats.submits_ms.push((submit_done - tick_start) * 1000.0);
        stats.flushes_ms.push((flush_done - flush_start) * 1000.0);
      }
      last_tick = tick_start;

      if switch == WARMUPS && !snapshot_done && elapsed >= 0.15 {
        snapshot_done = true;
        save_snapshot(out_dir, "group-dwm-150ms.bmp")?;
      }
    }

    if switch >= WARMUPS {
      stats.cpu_ms.push((cpu_seconds() - cpu_start) * 1000.0);
      stats.ticks.push(ticks);
    }
  }

  for thumbnail in thumbnails {
    // SAFETY: The IDs were returned by DWM and are released once.
    let _ = unsafe { DwmUnregisterThumbnail(thumbnail) };
  }
  probe_windows::set_visible(overlay, false);

  Ok(stats.summary(json!({
    "updates_per_tick": GROUP_WINDOWS,
    "commits_per_tick": 0,
    "property_calls_per_tick": GROUP_WINDOWS,
    "visuals": GROUP_WINDOWS,
    "parent_visuals": 0,
  })))
}

/// Captures the group area and writes it to `out_dir/name`.
fn save_snapshot(out_dir: &Path, name: &str) -> Result<(), String> {
  let frame = capture(GROUP_AREA)?;
  let path = out_dir.join(name);
  frame
    .save_bmp(&path)
    .map_err(|err| format!("save {path:?}: {err}"))
}

/// Captures the test area and writes it to `results/raw/{name}`.
fn save_area(name: &str) -> Result<(), String> {
  let dir = Path::new("results/raw");
  fs::create_dir_all(dir).map_err(|err| format!("create {dir:?}: {err}"))?;
  let frame = capture(AREA)?;
  let path = dir.join(name);
  frame
    .save_bmp(&path)
    .map_err(|err| format!("save {path:?}: {err}"))
}

/// Blocks until the next composition frame.
fn wait_frame() {
  // SAFETY: `DwmFlush` has no preconditions.
  let _ = unsafe { DwmFlush() };
}

/// Captures the test area repeatedly for `duration`.
fn capture_series(area: RECT, duration: Duration) -> Vec<SeriesSample> {
  let start = Instant::now();
  let mut samples = Vec::new();

  while start.elapsed() < duration {
    probe_windows::pump_messages();
    if let Ok(frame) = capture(area) {
      samples.push(SeriesSample {
        at_ms: start.elapsed().as_secs_f64() * 1000.0,
        patch: sample(&frame, PATCH_AT),
        marker: sample(&frame, MARKER_AT),
      });
    }
    thread::sleep(Duration::from_millis(2));
  }

  samples
}

/// Averages the patch area over a short window.
fn measure_patch(area: RECT, duration: Duration) -> Result<Rgb, String> {
  let start = Instant::now();
  let mut sum = (0.0_f64, 0.0_f64, 0.0_f64);
  let mut count = 0.0_f64;

  while start.elapsed() < duration {
    probe_windows::pump_messages();
    let frame = capture(area)?;
    if let Some(color) = frame.average_around(
      frame.width / 2,
      frame.height / 2,
      frame.width.min(frame.height),
    ) {
      sum.0 += color.0;
      sum.1 += color.1;
      sum.2 += color.2;
      count += 1.0;
    }
    thread::sleep(Duration::from_millis(4));
  }

  if count == 0.0 {
    return Err("no patch samples".to_string());
  }

  Ok((sum.0 / count, sum.1 / count, sum.2 / count))
}

/// Samples a small square around a point of the area-relative frame.
fn sample(frame: &Frame, at: (i32, i32)) -> Option<Rgb> {
  frame.average_around(at.0, at.1, 8)
}

/// Marker colors of a series.
fn series_marker(samples: &[SeriesSample]) -> Vec<Rgb> {
  samples.iter().filter_map(|sample| sample.marker).collect()
}

/// Summarizes a patch/marker series against the backdrop and native color.
fn summarize_series(samples: &[SeriesSample], background: Rgb, native: Rgb) -> Value {
  let patches: Vec<Rgb> =
    samples.iter().filter_map(|sample| sample.patch).collect();
  let markers = series_marker(samples);

  if patches.is_empty() {
    return json!({ "samples": samples.len(), "classification": "no_data" });
  }

  let marker_distinct = distinct_count(&markers, 25.0);
  let blank = patches.iter().filter(|p| distance(**p, background) < 8.0).count();
  let near_native =
    patches.iter().filter(|p| distance(**p, native) < 8.0).count();

  let classification = if marker_distinct > 1 {
    "live"
  } else if blank * 4 > patches.len() * 3 {
    "blank"
  } else if near_native * 4 > patches.len() * 3 {
    "retained_frozen"
  } else {
    "other"
  };

  let patch_min = patches
    .iter()
    .map(|p| luma(*p))
    .fold(f64::MAX, f64::min);
  let patch_max = patches
    .iter()
    .map(|p| luma(*p))
    .fold(f64::MIN, f64::max);

  json!({
    "samples": samples.len(),
    "duration_ms": samples.last().map(|sample| round(sample.at_ms)),
    "patch_samples": patches.len(),
    "marker_samples": markers.len(),
    "marker_distinct": marker_distinct,
    "blank_frames": blank,
    "near_native_frames": near_native,
    "patch_luma_min": round(patch_min),
    "patch_luma_max": round(patch_max),
    "classification": classification,
  })
}

/// Counts color clusters separated by at least `tolerance`.
fn distinct_count(colors: &[Rgb], tolerance: f64) -> usize {
  let mut clusters: Vec<Rgb> = Vec::new();
  for color in colors {
    if clusters
      .iter()
      .all(|cluster| distance(*cluster, *color) > tolerance)
    {
      clusters.push(*color);
    }
  }
  clusters.len()
}

/// Euclidean RGB distance.
fn distance(a: Rgb, b: Rgb) -> f64 {
  let dr = a.0 - b.0;
  let dg = a.1 - b.1;
  let db = a.2 - b.2;
  (dr * dr + dg * dg + db * db).sqrt()
}

/// Rec. 709 relative luminance.
fn luma(color: Rgb) -> f64 {
  0.2126 * color.0 + 0.7152 * color.1 + 0.0722 * color.2
}

/// Classifies how the proxy represents the source alpha.
fn classify_alpha(proxy: Rgb, native: Rgb, background: Rgb) -> &'static str {
  let opaque = source_over(native, background);
  let double = (
    0.7 * opaque.0 + 0.3 * native.0,
    0.7 * opaque.1 + 0.3 * native.1,
    0.7 * opaque.2 + 0.3 * native.2,
  );

  let candidates = [
    ("preserved", native),
    ("opaque", opaque),
    ("double_alpha", double),
  ];

  let mut best = ("other", f64::MAX);
  for (name, expected) in candidates {
    let error = distance(proxy, expected);
    if error < best.1 {
      best = (name, error);
    }
  }

  if best.1 < 12.0 {
    best.0
  } else {
    "other"
  }
}

/// Recovers the fully opaque source color from a 70% native composite.
fn source_over(color: Rgb, background: Rgb) -> Rgb {
  (
    ((color.0 - 0.3 * background.0) / 0.7).clamp(0.0, 255.0),
    ((color.1 - 0.3 * background.1) / 0.7).clamp(0.0, 255.0),
    ((color.2 - 0.3 * background.2) / 0.7).clamp(0.0, 255.0),
  )
}

/// Serializes a color for the report.
fn rgb_json(color: Rgb) -> Value {
  json!([round(color.0), round(color.1), round(color.2)])
}

/// Serializes a rectangle for the report.
fn rect_json(rect: RECT) -> Value {
  json!({
    "left": rect.left,
    "top": rect.top,
    "right": rect.right,
    "bottom": rect.bottom,
  })
}
