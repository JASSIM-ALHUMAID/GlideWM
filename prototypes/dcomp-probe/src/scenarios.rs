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
  shell_view::{dwm_cloaked_flags, set_dwm_cloak, ShellViews},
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
pub fn run_matrix(shell: &ShellViews, modes: &[HideMode]) -> Value {
  match matrix_impl(shell, modes) {
    Ok(value) => value,
    Err(err) => json!({ "error": err }),
  }
}

fn matrix_impl(shell: &ShellViews, modes: &[HideMode]) -> Result<Value, String> {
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
    cases.push(run_matrix_case(
      case, backdrop, overlay, shell, background, modes,
    ));
  }

  probe_windows::set_visible(overlay, false);
  // SAFETY: The windows belong to this process.
  unsafe {
    let _ = DestroyWindow(overlay);
    let _ = DestroyWindow(backdrop);
  }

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
  modes: &[HideMode],
) -> Value {
  match matrix_case_impl(case, backdrop, overlay, shell, background, modes) {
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
  modes_to_run: &[HideMode],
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
  let source = fixture.source()?;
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

  let mut modes = Vec::new();
  for &mode in modes_to_run {
    stage(&format!("{}: mode {}", case.name(), mode.name()));
    modes.push(run_hide_mode(
      &composition,
      &fixture,
      source,
      shell,
      mode,
      background,
      native,
    ));
  }

  stage("cleanup");
  let _ = composition.clear();
  drop(composition);

  Ok(json!({
    "case": case.name(),
    "native_patch": rgb_json(native),
    "modes": modes,
  }))
}

/// Hide mechanism exercised on one source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HideMode {
  /// `ShowWindow(SW_HIDE)` by the owning process.
  OwnerHide,
  /// DWM cloak (`DWMWA_CLOAK`), the cloak Microsoft recommends for
  /// keeping layered content composed.
  DwmCloak,
  /// Shell application-view cloak, GlideWM's production hide path.
  ShellCloak,
}

impl HideMode {
  /// All hide modes, in the order they were first measured.
  pub const ALL: [Self; 3] =
    [Self::DwmCloak, Self::OwnerHide, Self::ShellCloak];

  /// Parses a mode name from the command line.
  pub fn parse(value: &str) -> Option<Self> {
    match value {
      "dwm_cloak" => Some(Self::DwmCloak),
      "owner_hide" => Some(Self::OwnerHide),
      "shell_cloak" => Some(Self::ShellCloak),
      _ => None,
    }
  }

  /// Name used in the report.
  const fn name(self) -> &'static str {
    match self {
      Self::OwnerHide => "owner_hide",
      Self::DwmCloak => "dwm_cloak",
      Self::ShellCloak => "shell_cloak",
    }
  }

  /// Applies or clears the hide mechanism.
  fn apply(
    self,
    fixture: &Fixture,
    source: HWND,
    shell: &ShellViews,
    hidden: bool,
  ) -> Result<(), String> {
    match self {
      Self::OwnerHide => {
        fixture.set_visible(!hidden);
        Ok(())
      }
      Self::DwmCloak => set_dwm_cloak(source, hidden),
      Self::ShellCloak => shell.set_cloak(source, hidden),
    }
  }
}

/// Acquires a fresh surface, measures it, then applies one hide mode.
fn run_hide_mode(
  composition: &Composition,
  fixture: &Fixture,
  source: HWND,
  shell: &ShellViews,
  mode: HideMode,
  background: Rgb,
  native: Rgb,
) -> Value {
  match hide_mode_impl(
    composition,
    fixture,
    source,
    shell,
    mode,
    background,
    native,
  ) {
    Ok(value) => value,
    Err(err) => json!({ "mode": mode.name(), "error": err }),
  }
}

fn hide_mode_impl(
  composition: &Composition,
  fixture: &Fixture,
  source: HWND,
  shell: &ShellViews,
  mode: HideMode,
  background: Rgb,
  native: Rgb,
) -> Result<Value, String> {
  let surface = match composition.surface_from_hwnd(source) {
    Ok(surface) => surface,
    Err(err) => {
      return Ok(json!({
        "mode": mode.name(),
        "acquire": format!("{err}"),
      }));
    }
  };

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
  wait_frame();

  // The source may have been raised above the overlay by its owner, so
  // put the overlay back on top before every measurement.
  probe_windows::raise_overlay(composition.window());
  probe_windows::pump_for(Duration::from_millis(200));

  let visible_frame = capture(AREA)?;
  let visible_patch = sample(&visible_frame, PATCH_AT);
  let visible_series = capture_series(AREA, Duration::from_millis(400));

  let hide_error = mode.apply(fixture, source, shell, true).err();
  probe_windows::pump_for(Duration::from_millis(150));
  let flags = dwm_cloaked_flags(source);
  let hidden = summarize_series(
    &capture_series(AREA, Duration::from_millis(700)),
    background,
    native,
  );

  let undo_error = mode.apply(fixture, source, shell, false).err();
  probe_windows::pump_for(Duration::from_millis(150));
  let revealed = summarize_series(
    &capture_series(AREA, Duration::from_millis(400)),
    background,
    native,
  );

  let _ = composition.remove_all();

  Ok(json!({
    "mode": mode.name(),
    "acquire": "S_OK",
    "visible": {
      "patch": visible_patch.map(rgb_json),
      "alpha_class": visible_patch.map(|p| classify_alpha(p, native, background)),
      "marker_distinct": distinct_count(&series_marker(&visible_series), 25.0),
    },
    "hidden": {
      "apply_error": hide_error,
      "dwm_cloaked_flags": flags,
      "series": hidden,
    },
    "revealed": {
      "apply_error": undo_error,
      "series": revealed,
    },
  }))
}

/// A source window plus the way its owner shows and hides it.
enum Fixture {
  Helper(Helper),
  Owned(HWND),
}

impl Fixture {
  /// Handle of the source window.
  fn source(&self) -> Result<HWND, String> {
    match self {
      Self::Helper(helper) => helper.first_window(),
      Self::Owned(window) => Ok(*window),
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

/// Runs a shell-view diagnostic over probe, foreground and helper windows.#[must_use]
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
  let source = helper.first_window()?;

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
    let mut outcome = "missing".to_string();
    loop {
      match shell.has_view(window) {
        Ok(true) => {
          outcome = format!(
            "present after {}ms",
            started.elapsed().as_millis()
          );
          break;
        }
        Ok(false) => {}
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

  let _ = composition.clear();
  // SAFETY: The windows belong to this process.
  unsafe {
    let _ = DestroyWindow(overlay);
    let _ = DestroyWindow(backdrop);
  }

  Ok(json!({ "rows": rows }))
}

/// Runs the handoff flash experiment.
///
/// The source is hidden and revealed by its owner (`ShowWindow`). The
/// production shell cloak is not applied here: the unsigned probe has no
/// shell application view for foreign windows.
#[must_use]
pub fn run_handoff(out_dir: &Path) -> Value {
  match handoff_impl(out_dir) {
    Ok(value) => value,
    Err(err) => json!({ "error": err }),
  }
}

fn handoff_impl(out_dir: &Path) -> Result<Value, String> {
  let _backdrop = probe_windows::create_backdrop(AREA)?;
  let helper = Helper::spawn(SourceSpec {
    kind: HelperKind::Layered70,
    count: 1,
    x: SOURCE_X,
    y: SOURCE_Y,
    width: SRC_W,
    height: SRC_H,
  })?;
  let source = helper.first_window()?;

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
  let _ = save_area(out_dir, "handoff-native.bmp");

  helper.send(WM_PROBE_HIDE);
  set_thumbnail(thumbnail, destination, source_rect, 255, true)?;
  probe_windows::pump_for(Duration::from_millis(250));
  let thumb_only = measure_patch(patch_area, Duration::from_millis(300))?;
  let _ = save_area(out_dir, "handoff-thumb-only.bmp");

  helper.send(WM_PROBE_SHOW);
  probe_windows::pump_for(Duration::from_millis(250));
  let overlap = measure_patch(patch_area, Duration::from_millis(300))?;
  let _ = save_area(out_dir, "handoff-overlap.bmp");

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
  for pair in samples.windows(2) {
    let (at, color) = &pair[0];
    let (next_at, _) = &pair[1];
    if distance(*color, native) > 10.0 {
      if off_native_start.is_none() {
        off_native_start = Some(*at);
      }
      off_native_duration += next_at - at;
    }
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

/// Captures the test area and writes it to `dir/name`.
fn save_area(dir: &Path, name: &str) -> Result<(), String> {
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

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn source_over_recovers_the_opaque_color() {
    let background = (232.0, 232.0, 232.0);
    let native = (219.0, 130.0, 98.0);
    let source = source_over(native, background);

    assert!((source.0 - 213.4).abs() < 0.5, "{source:?}");
    assert!((source.1 - 86.3).abs() < 0.5, "{source:?}");
    assert!((source.2 - 40.6).abs() < 0.5, "{source:?}");
  }

  #[test]
  fn classify_alpha_distinguishes_the_three_cases() {
    let background = (232.0, 232.0, 232.0);
    let native = (219.0, 130.0, 98.0);
    let opaque = source_over(native, background);
    let double = (
      0.7 * opaque.0 + 0.3 * native.0,
      0.7 * opaque.1 + 0.3 * native.1,
      0.7 * opaque.2 + 0.3 * native.2,
    );

    assert_eq!(classify_alpha(native, native, background), "preserved");
    assert_eq!(classify_alpha(opaque, native, background), "opaque");
    assert_eq!(classify_alpha(double, native, background), "double_alpha");
    assert_eq!(
      classify_alpha((0.0, 255.0, 0.0), native, background),
      "other"
    );
  }

  #[test]
  fn distinct_count_clusters_near_colors() {
    let colors = [
      (10.0, 10.0, 10.0),
      (12.0, 11.0, 9.0),
      (200.0, 0.0, 0.0),
      (201.0, 2.0, 1.0),
    ];

    assert_eq!(distinct_count(&colors, 25.0), 2);
  }

  #[test]
  fn summarize_reports_percentiles() {
    let summary = summarize(&[1.0, 2.0, 3.0, 4.0]);

    assert_eq!(summary["count"], 4);
    assert_eq!(summary["median"], 3.0);
    assert_eq!(summary["max"], 4.0);
    assert_eq!(summary["over_25ms"], 0);
  }

  #[test]
  fn summarize_handles_empty_input() {
    assert_eq!(summarize(&[])["count"], 0);
  }
}
