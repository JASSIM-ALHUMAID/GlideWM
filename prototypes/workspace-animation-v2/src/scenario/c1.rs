//! Scenario C1: capture a real outgoing workspace.
//!
//! The run takes one clean DXGI Desktop Duplication image of the primary
//! output **before this scenario creates any overlay**, copies it on the
//! GPU before releasing the frame, and presents the copy through a
//! DirectComposition surface backed by the same D3D11 device. Device
//! initialization, duplication setup, first usable frame, GPU copy and
//! first presentation are measured separately.
//!
//! Coverage is verified with a marker before anything is hidden: a few
//! pixels of the presented image are read back through a small staging
//! texture and compared with the colors the fixture scene paints at those
//! positions. The readback is measured separately and stays out of the
//! normal switch path; no image is written to disk.
//!
//! A desktop capture is flattened: it contains whatever was visible
//! (wallpaper, taskbar, notifications, other applications, pointer
//! pixels). The report records what could actually be observed and what
//! cannot be verified from one capture.
//!
//! Every wait is sliced so [`compose::pump_messages`] runs regularly and
//! ESC cancels the run. The presentation overlay and the capture session
//! are destroyed on the thread that created them, on every exit path.

use std::{
  mem::size_of,
  sync::atomic::{AtomicBool, Ordering},
  time::{Duration, Instant},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use windows::{
  core::{w, ComInterface, PCWSTR, PWSTR},
  Win32::{
    Foundation::{
      CloseHandle, BOOL, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT,
      WPARAM,
    },
    Graphics::{
      Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
        D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
        D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_STAGING,
      },
      DirectComposition::{
        DCompositionCreateDevice, IDCompositionDevice,
        IDCompositionDevice2, IDCompositionDevice3, IDCompositionSurface,
        IDCompositionSurfaceFactory, IDCompositionTarget,
        IDCompositionVisual,
      },
      Dwm::DwmFlush,
      Dxgi::{
        Common::{
          DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM,
          DXGI_SAMPLE_DESC,
        },
        IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_SCALING_STRETCH,
        DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        DXGI_USAGE_RENDER_TARGET_OUTPUT,
      },
      Gdi::{
        BeginPaint, EndPaint, GetMonitorInfoW, MonitorFromPoint,
        MONITORINFO, MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT,
      },
    },
    System::{
      LibraryLoader::GetModuleHandleW,
      Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
      },
    },
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, GetForegroundWindow,
      GetWindowRect, GetWindowThreadProcessId, RegisterClassW,
      SetLayeredWindowAttributes, ShowWindow, HTTRANSPARENT, LWA_ALPHA,
      SW_SHOWNOACTIVATE, WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WNDCLASSW,
      WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
      WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
      WS_VISIBLE,
    },
  },
};

use super::Options;
use crate::{
  capture_duplication::{
    Acquisition, CapturedImage, DesktopDuplication, FrameInfo, OutputInfo,
    SwitchTag,
  },
  compose, fixtures,
  metrics::Qpc,
  report::{Backend, Environment, Outcome, RectInfo, SwitchRow},
};

/// Longest single `AcquireNextFrame` wait, so ESC is polled regularly.
const ACQUIRE_SLICE: Duration = Duration::from_millis(50);

/// Bound of the extra capture that checks whether the overlay is visible.
const OVERLAY_CHECK_TIMEOUT: Duration = Duration::from_millis(250);

/// Tolerance of the marker color comparison, per channel.
const MARKER_TOLERANCE: u8 = 8;

/// Maximum number of marker pixels sampled from the presented image.
const MAX_MARKERS: usize = 24;

/// Smallest fixture side length that the marker points are valid for.
const MIN_MARKER_FIXTURE: i32 = 140;

/// Wallpaper candidates of the observation readback, relative to the test
/// area origin.
const WALLPAPER_CANDIDATES: [(i32, i32); 4] =
  [(2, 2), (2, -2), (-2, 2), (-2, -2)];

/// Window class of the C1 presentation overlay.
const OVERLAY_CLASS: PCWSTR = w!("GlideWMProbeV2C1Overlay");

/// Whether the overlay class was registered in this process.
static OVERLAY_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Runs scenario C1.
///
/// Returns the JSON payload consumed by
/// [`crate::report::Report::from_payload`]: one [`SwitchRow`] for the
/// capture attempt, the per-phase measurements and the verdict.
///
/// # Errors
///
/// Returns an error for probe-level failures (no clock, no fixtures, a
/// monitor that cannot be read, an overlay window that cannot be created).
/// Capture and presentation failures are expected experimental outcomes
/// and are reported in the row and the verdict instead.
pub fn run(
  options: &Options,
  _environment: &Environment,
) -> Result<Value> {
  let qpc = Qpc::new().context("initialize QPC")?;
  let started = qpc.now();
  let area = fixtures::test_area(options.fullscreen)
    .context("compute the test area")?;
  let monitor = primary_monitor().context("read the primary monitor")?;
  let fixtures = discover_fixtures(options)?;
  let window_count = u32::try_from(fixtures.len()).unwrap_or(u32::MAX);

  let mut row = SwitchRow::new(1, Backend::C1, window_count);
  let mut reasons: Vec<String> = Vec::new();
  let mut cancelled = false;

  // ---------------------------------------------------------------------
  // 1-2. Capture first: no overlay of this scenario exists yet, so the
  // departure image cannot contain it.
  // ---------------------------------------------------------------------
  let mut session: Option<DesktopDuplication> = None;
  let mut image: Option<CapturedImage> = None;
  let mut frame_info: Option<FrameInfo> = None;
  let mut acquire_ms: Option<f64> = None;
  let mut copy_ms: Option<f64> = None;
  let mut timed_out = false;
  let mut open_notes = Value::Null;
  let mut acquire_notes = Value::Null;
  let session_locked = lock_screen_visible();

  match DesktopDuplication::primary_output_index() {
    Ok(output_index) => {
      let open_start = qpc.now();
      match DesktopDuplication::open(output_index) {
        Ok(mut opened) => {
          let timings = opened.open_timings();
          open_notes = json!({
            "output_index": output_index,
            "output_lookup_ms": timings.output_lookup_ms,
            "device_ms": timings.device_ms,
            "duplication_ms": timings.duplication_ms,
            "total_ms": qpc.elapsed_ms(open_start),
          });

          let tag = opened.tag(1);
          let output = *opened
            .output()
            .ok_or_else(|| anyhow!("capture session has no output"))?;
          let (width, height) = output.image_size();
          let copy_rect = RECT {
            left: 0,
            top: 0,
            right: i32::try_from(width).unwrap_or(i32::MAX),
            bottom: i32::try_from(height).unwrap_or(i32::MAX),
          };

          match wait_for_departure_frame(
            &mut opened,
            tag,
            options.capture_timeout,
            &qpc,
            copy_rect,
          ) {
            Ok(frame) => {
              acquire_notes = json!({
                "waited_ms": frame.acquire_ms,
                "timed_out": frame.timed_out,
                "skipped": frame.skipped,
                "frame_info": frame.info.map(frame_info_json),
              });
              image = frame.image;
              frame_info = frame.info;
              acquire_ms = frame.acquire_ms;
              copy_ms = frame.copy_ms;
              cancelled = frame.cancelled;
              timed_out = frame.timed_out;

              if timed_out {
                reasons.push(format!(
                  "no usable frame within {:.0} ms (static desktop or \
                   pointer-only updates)",
                  options.capture_timeout.as_secs_f64() * 1000.0
                ));
                if session_locked {
                  reasons.push(
                    "the Windows lock screen owns the foreground window: \
                     Desktop Duplication delivers no frames while the \
                     session is locked"
                      .to_string(),
                  );
                }
              }
            }
            Err(error) => {
              reasons.push(format!("acquire a frame: {error:#}"));
            }
          }

          // Keep the device alive for the presentation.
          session = Some(opened);
        }
        Err(error) => {
          reasons.push(format!("open the capture session: {error}"));
        }
      }
    }
    Err(error) => {
      reasons.push(format!("find the primary output: {error}"))
    }
  }

  let output = session
    .as_ref()
    .and_then(DesktopDuplication::output)
    .copied();

  // ---------------------------------------------------------------------
  // 3-4. Copy on the GPU (already done), then present the copy through a
  // DirectComposition surface and prove first coverage with the marker.
  // ---------------------------------------------------------------------
  let mut host: Option<PresentationHost> = None;
  let mut drawn: Option<DrawnPresentation> = None;
  let mut marker_check: Option<MarkerCheck> = None;
  let mut first_submit_ms: Option<f64> = None;
  let mut surface_bytes = 0_u64;

  if let (Some(opened), Some(captured), Some(output)) =
    (session.as_ref(), image.as_ref(), output.as_ref())
  {
    if let (Some(device), Some(context)) =
      (opened.device(), opened.context())
    {
      let source =
        translate_rect(area, -output.bounds.left, -output.bounds.top);
      let (image_width, image_height) = captured.size();
      let inside = source.left >= 0
        && source.top >= 0
        && i64::from(source.right) <= i64::from(image_width)
        && i64::from(source.bottom) <= i64::from(image_height);

      if !inside {
        reasons.push(format!(
          "test area {:?} is outside the captured \
           {image_width}x{image_height} output image",
          RectInfo::from(area)
        ));
      } else if !output.rotation.is_upright() {
        reasons.push(format!(
          "output rotation {} cannot be presented 1:1",
          output.rotation.as_str()
        ));
      } else {
        let markers = marker_points(&fixtures, area);

        // A failing presentation must not lose the capture measurements:
        // the error is reported in the verdict instead of aborting the
        // run.
        match PresentationHost::create(area, device) {
          Ok(presentation) => {
            match presentation
              .draw(device, context, captured, source, &markers, &qpc)
            {
              Ok(result) => {
                surface_bytes = presentation.bytes();
                marker_check =
                  Some(compare_markers(&markers, &result.marker_colors));
                drawn = Some(result);
                // The first commit that presents the image is the first
                // submission; later probe work must not inflate it.
                first_submit_ms = Some(qpc.elapsed_ms(started));
              }
              Err(error) => {
                reasons
                  .push(format!("present the captured image: {error:#}"));
              }
            }

            host = Some(presentation);
          }
          Err(error) => reasons.push(format!(
            "create the C1 presentation overlay: {error:#}"
          )),
        }
      }
    } else {
      reasons.push(
        "presentation skipped: the capture session is not open"
          .to_string(),
      );
    }
  } else if image.is_none() {
    reasons.push("presentation skipped: no captured image".to_string());
  }

  if let Some(check) = marker_check.as_ref() {
    if !check.covered() {
      reasons.push(format!(
        "marker coverage {}/{}: the presented image did not match the \
         expected fixture colors",
        check.matched, check.checked
      ));
    }
  }

  // ---------------------------------------------------------------------
  // 5. Flattened-desktop observations, read from the private copy only.
  // ---------------------------------------------------------------------
  let mut observations = Value::Null;
  let observation_start = qpc.now();
  if let (Some(opened), Some(captured), Some(output)) =
    (session.as_ref(), image.as_ref(), output.as_ref())
  {
    if let (Some(device), Some(context)) =
      (opened.device(), opened.context())
    {
      match observe_desktop(
        device, context, captured, &fixtures, &monitor, area, output,
      ) {
        Ok(value) => observations = value,
        Err(error) => {
          observations = json!({ "error": format!("{error:#}") });
        }
      }
    }
  }
  let observation_ms = qpc.elapsed_ms(observation_start);

  // ---------------------------------------------------------------------
  // 5b. Is the probe's own overlay duplicated by a later capture? The
  // departure capture above cannot contain it; this check proves what a
  // capture taken while the overlay is visible would see.
  // ---------------------------------------------------------------------
  let mut overlay_duplicated = Value::Null;
  if let (Some(opened), Some(presentation), Some(captured)) =
    (session.as_mut(), host.as_ref(), image.as_ref())
  {
    match check_overlay_duplication(
      opened,
      presentation,
      area,
      captured,
      &qpc,
    ) {
      Ok(Some(duplicated)) => overlay_duplicated = json!(duplicated),
      Ok(None) => {
        overlay_duplicated = json!("not_observed");
      }
      Err(error) => {
        overlay_duplicated = json!({ "error": format!("{error:#}") });
      }
    }
  }

  // ---------------------------------------------------------------------
  // 6. Row, measurements and verdict.
  // ---------------------------------------------------------------------
  let covered = marker_check.as_ref().map(MarkerCheck::covered);
  let upright = output
    .as_ref()
    .is_none_or(|output| output.rotation.is_upright());
  let clean = image.is_some()
    && covered == Some(true)
    && upright
    && !timed_out
    && frame_info.is_none_or(|info| !info.protected_content_masked_out);

  let budget_ms = options.capture_timeout.as_secs_f64() * 1000.0;
  let within_budget =
    image.is_some() && acquire_ms.is_some_and(|ms| ms <= budget_ms);

  let outcome = if cancelled {
    Outcome::Cancelled
  } else if clean {
    Outcome::Completed
  } else if timed_out {
    Outcome::Timeout
  } else {
    Outcome::Failed
  };

  row.capture_ms = match (acquire_ms, copy_ms) {
    (Some(acquire), Some(copy)) => Some(acquire + copy),
    _ => None,
  };
  row.gpu_copy_ms = copy_ms;
  row.first_submit_ms = first_submit_ms;
  row.peak_bytes =
    Some(image.as_ref().map_or(0, CapturedImage::bytes) + surface_bytes);
  row.outcome = Some(outcome);
  row.fallback_reason = if reasons.is_empty() {
    None
  } else {
    Some(reasons.join("; "))
  };

  // Tear down on the owner thread before returning.
  let content_name =
    host.as_ref().map_or("none", PresentationHost::content_name);
  let dcomp_interface =
    host.as_ref().map_or("none", PresentationHost::interface);
  let surface_fallback =
    host.as_ref().and_then(PresentationHost::surface_fallback);

  drop(host);
  if let Some(opened) = session.as_mut() {
    opened.close();
  }
  drop(session);

  let status = if cancelled { "cancelled" } else { "ok" };
  let capture = json!({
    "output": output.map(output_json),
    "session_locked": session_locked,
    "open": open_notes,
    "acquire": acquire_notes,
    "copy": {
      "usable": image.is_some(),
      "ms": copy_ms,
      "bytes": image.as_ref().map_or(0, CapturedImage::bytes),
    },
    "presentation": drawn.as_ref().map_or(Value::Null, |drawn| json!({
      "content": content_name,
      "dcomp_interface": dcomp_interface,
      "surface_fallback": surface_fallback,
      "copy_ms": drawn.copy_ms,
      "submit_ms": drawn.submit_ms,
      "marker_readback_ms": drawn.readback_ms,
      "marker": marker_check.as_ref().map_or(Value::Null, |check| json!({
        "checked": check.checked,
        "matched": check.matched,
        "tolerance": MARKER_TOLERANCE,
        "mismatches": check.mismatches,
      })),
      "covered": covered,
      "presented_bytes": surface_bytes,
    })),
    "observation_readback_ms": observation_ms,
    "flattened_desktop": observations,
    "probe_overlay_duplicated": overlay_duplicated,
    "caveat": "a desktop capture is flattened: wallpaper, taskbar, \
               notifications, other applications and already blended \
               transparency are part of the image",
  });

  let verdict = json!({
    "can_acquire_clean_image": clean,
    "within_budget": within_budget,
    "budget_ms": budget_ms,
    "capture_usable": image.is_some(),
    "presented_first": covered == Some(true),
    "reasons": reasons,
  });

  Ok(json!({
    "status": status,
    "switches": [row],
    "capture": capture,
    "verdict": verdict,
  }))
}

/// Outcome of waiting for one usable departure frame.
#[derive(Default)]
struct DepartureFrame {
  /// Metadata of the last frame seen.
  info: Option<FrameInfo>,
  /// Time from the first acquire to the copied image.
  acquire_ms: Option<f64>,
  /// Time spent copying the image on the GPU.
  copy_ms: Option<f64>,
  /// Reasons frames were skipped, in order.
  skipped: Vec<&'static str>,
  /// Whether the timeout elapsed (normal on a static desktop).
  timed_out: bool,
  /// Whether the emergency cancel key stopped the wait.
  cancelled: bool,
  /// Private GPU copy, when a usable frame was copied.
  image: Option<CapturedImage>,
}

/// Acquires and copies one usable frame within `timeout`.
///
/// Every wait is sliced so the message pump and the ESC check run
/// regularly. A pointer-only frame is released and retried because it
/// carries no desktop image.
fn wait_for_departure_frame(
  session: &mut DesktopDuplication,
  tag: SwitchTag,
  timeout: Duration,
  qpc: &Qpc,
  copy_rect: RECT,
) -> Result<DepartureFrame> {
  let started = qpc.now();
  let deadline = Instant::now() + timeout;
  let mut result = DepartureFrame::default();

  loop {
    if compose::pump_messages() {
      result.cancelled = true;
      return Ok(result);
    }

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
      result.acquire_ms = Some(qpc.elapsed_ms(started));
      result.timed_out = true;
      return Ok(result);
    }

    match session.acquire(tag, remaining.min(ACQUIRE_SLICE))? {
      Acquisition::Timeout => {}
      Acquisition::Skipped(skipped) => {
        result.info = Some(skipped.info);
        result.skipped.push(skipped.reason.as_str());
      }
      Acquisition::Frame(mut frame) => {
        result.info = Some(frame.info());
        result.acquire_ms = Some(qpc.elapsed_ms(started));
        let copy_start = qpc.now();
        result.image = Some(frame.copy(copy_rect)?);
        result.copy_ms = Some(qpc.elapsed_ms(copy_start));
        return Ok(result);
      }
    }
  }
}

/// JSON summary of one frame's metadata.
fn frame_info_json(info: FrameInfo) -> Value {
  json!({
    "accumulated_frames": info.accumulated_frames,
    "last_present_time": info.last_present_time,
    "last_mouse_update_time": info.last_mouse_update_time,
    "rects_coalesced": info.rects_coalesced,
    "protected_content_masked_out": info.protected_content_masked_out,
    "pointer_visible": info.pointer_visible,
    "pointer_shape_bytes": info.pointer_shape_buffer_size,
    "pointer_only": info.pointer_only(),
    "pointer_delivered_separately": info.has_pointer_update(),
  })
}

/// JSON summary of the duplicated output.
fn output_json(output: OutputInfo) -> Value {
  let (width, height) = output.image_size();

  json!({
    "bounds": RectInfo::from(output.bounds),
    "mode_width": output.mode_width,
    "mode_height": output.mode_height,
    "image_width": width,
    "image_height": height,
    "rotation": output.rotation.as_str(),
    "attached": output.attached,
  })
}

/// Collects the helper's fixture rectangles, ordered by position.
///
/// Only the window rectangles are read: the report must not contain window
/// identifiers or titles.
fn discover_fixtures(options: &Options) -> Result<Vec<RECT>> {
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
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid writable `RECT` and the handle belongs to
    // the fixture helper; an invalid handle fails instead of being
    // dereferenced.
    unsafe { GetWindowRect(window, &raw mut rect) }
      .map_err(|error| anyhow!("GetWindowRect: {error}"))?;
    discovered.push(rect);
  }

  discovered.sort_by_key(|rect| (rect.top, rect.left));

  Ok(discovered)
}

/// Bounds and work area of the primary monitor.
struct MonitorMetrics {
  /// Full monitor rectangle.
  bounds: RECT,
  /// Monitor rectangle minus the taskbar and app bars.
  work_area: RECT,
}

/// Reads the primary monitor.
fn primary_monitor() -> Result<MonitorMetrics> {
  // SAFETY: `MonitorFromPoint` has no preconditions; the primary monitor
  // contains the origin of the virtual screen. `info` is a valid writable
  // `MONITORINFO` with its size field set.
  unsafe {
    let monitor =
      MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
    let mut info = MONITORINFO {
      cbSize: size_of::<MONITORINFO>() as u32,
      ..MONITORINFO::default()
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

/// Whether the Windows lock screen owns the foreground window.
///
/// Desktop Duplication delivers no frame while the session is locked: the
/// lock screen is not part of the duplicated desktop. Without this hint a
/// locked session would look exactly like a static desktop.
fn lock_screen_visible() -> bool {
  // Process that hosts the lock screen.
  const LOCK_APP: &str = "LockApp.exe";

  // SAFETY: Every handle is owned by this function and closed before it
  // returns; the out-pointers are valid writable values and the window
  // handle is only passed to APIs that validate it.
  unsafe {
    let window = GetForegroundWindow();
    if window.0 == 0 {
      return false;
    }

    let mut process_id = 0_u32;
    GetWindowThreadProcessId(window, Some(&raw mut process_id));
    if process_id == 0 {
      return false;
    }

    let Ok(process) = OpenProcess(
      PROCESS_QUERY_LIMITED_INFORMATION,
      BOOL::from(false),
      process_id,
    ) else {
      return false;
    };

    let mut buffer = [0_u16; 260];
    let mut length = u32::try_from(buffer.len()).unwrap_or(0);
    let queried = QueryFullProcessImageNameW(
      process,
      PROCESS_NAME_WIN32,
      PWSTR(buffer.as_mut_ptr()),
      &raw mut length,
    );
    let _ = CloseHandle(process);

    if queried.is_err() {
      return false;
    }

    let path = String::from_utf16_lossy(
      &buffer[..usize::try_from(length).unwrap_or(0).min(buffer.len())],
    );

    path
      .rsplit('\\')
      .next()
      .is_some_and(|name| name.eq_ignore_ascii_case(LOCK_APP))
  }
}

/// Translates a rectangle, saturating at the integer limits.
fn translate_rect(rect: RECT, dx: i32, dy: i32) -> RECT {
  RECT {
    left: rect.left.saturating_add(dx),
    top: rect.top.saturating_add(dy),
    right: rect.right.saturating_add(dx),
    bottom: rect.bottom.saturating_add(dy),
  }
}

/// Whether `rect` contains `point` (touching edges count as inside).
fn rect_contains(rect: RECT, point: POINT) -> bool {
  point.x >= rect.left
    && point.y >= rect.top
    && point.x < rect.right
    && point.y < rect.bottom
}

/// Checkerboard color painted at fixture-local `(x, y)`.
fn checker_rgb(x: i32, y: i32) -> (u8, u8, u8) {
  let column = x.div_euclid(fixtures::CHECKER_SIZE);
  let row = y.div_euclid(fixtures::CHECKER_SIZE);

  if (row + column) % 2 == 0 {
    fixtures::CHECKER_LIGHT
  } else {
    fixtures::CHECKER_DARK
  }
}

/// One pixel of the presented image checked against an expected color.
struct Marker {
  /// Position in surface (overlay-local) coordinates.
  surface: POINT,
  /// Color the fixture scene paints there.
  expected: (u8, u8, u8),
  /// What the pixel represents.
  label: &'static str,
  /// Index of the fixture the pixel belongs to.
  fixture: usize,
}

/// Builds the marker pixels of the fixture scene.
///
/// The points avoid text, antialiased edges and the changing phase
/// markers: they sit on the frame border, the flat patch, the obstruction
/// patch and the checkerboard.
fn marker_points(fixture_rects: &[RECT], area: RECT) -> Vec<Marker> {
  let mut markers = Vec::new();

  for (index, rect) in fixture_rects.iter().copied().enumerate() {
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;

    if width < MIN_MARKER_FIXTURE || height < MIN_MARKER_FIXTURE {
      continue;
    }

    let mut push = |x: i32, y: i32, expected, label| {
      let point = POINT { x, y };
      if rect_contains(area, point) {
        markers.push(Marker {
          // The surface starts at the test area origin.
          surface: POINT {
            x: point.x - area.left,
            y: point.y - area.top,
          },
          expected,
          label,
          fixture: index,
        });
      }
    };

    push(
      rect.left + width - 44,
      rect.top + 96,
      fixtures::PATCH_RGB,
      "patch",
    );
    push(
      rect.left + width - 16,
      rect.top + height / 2,
      fixtures::OBSTRUCTION_RGB,
      "obstruction",
    );

    if index == 0 {
      push(rect.left + 1, rect.top + 1, fixtures::FRAME_RGB, "frame");
      push(
        rect.left + 6,
        rect.top + height / 2,
        checker_rgb(6, height / 2),
        "checker",
      );
    }
  }

  markers.truncate(MAX_MARKERS);
  markers
}

/// Result of comparing marker pixels with the expected colors.
struct MarkerCheck {
  /// Number of compared pixels.
  checked: usize,
  /// Number of matching pixels.
  matched: usize,
  /// Mismatching pixels as JSON objects.
  mismatches: Vec<Value>,
}

impl MarkerCheck {
  /// Whether every checked pixel matched (and at least one was checked).
  fn covered(&self) -> bool {
    self.checked > 0 && self.matched == self.checked
  }
}

/// Compares read-back colors with the marker expectations.
fn compare_markers(
  markers: &[Marker],
  colors: &[(u8, u8, u8)],
) -> MarkerCheck {
  let mut check = MarkerCheck {
    checked: 0,
    matched: 0,
    mismatches: Vec::new(),
  };

  for (marker, actual) in markers.iter().zip(colors) {
    check.checked += 1;

    if close_color(*actual, marker.expected, MARKER_TOLERANCE) {
      check.matched += 1;
    } else {
      check.mismatches.push(json!({
        "label": marker.label,
        "fixture": marker.fixture,
        "x": marker.surface.x,
        "y": marker.surface.y,
        "expected": [marker.expected.0, marker.expected.1, marker.expected.2],
        "actual": [actual.0, actual.1, actual.2],
      }));
    }
  }

  check
}

/// Whether two RGB colors differ by at most `tolerance` per channel.
fn close_color(
  actual: (u8, u8, u8),
  expected: (u8, u8, u8),
  tolerance: u8,
) -> bool {
  actual.0.abs_diff(expected.0) <= tolerance
    && actual.1.abs_diff(expected.1) <= tolerance
    && actual.2.abs_diff(expected.2) <= tolerance
}

/// Probes the flattened desktop for observable content.
///
/// Samples the wallpaper (a point of the test area not covered by a
/// fixture), the taskbar (when it lies inside the captured monitor) and
/// records what a single capture cannot verify.
fn observe_desktop(
  device: &ID3D11Device,
  context: &ID3D11DeviceContext,
  image: &CapturedImage,
  fixture_rects: &[RECT],
  monitor: &MonitorMetrics,
  area: RECT,
  output: &OutputInfo,
) -> Result<Value> {
  let mut points: Vec<POINT> = Vec::new();

  // Wallpaper: a test-area corner that no fixture covers, in image
  // (surface) coordinates.
  let wallpaper = WALLPAPER_CANDIDATES.iter().find_map(|(dx, dy)| {
    let desktop = POINT {
      x: if *dx < 0 {
        area.right + dx
      } else {
        area.left + dx
      },
      y: if *dy < 0 {
        area.bottom + dy
      } else {
        area.top + dy
      },
    };

    let covered = fixture_rects
      .iter()
      .any(|fixture| rect_contains(*fixture, desktop));

    (!covered).then_some(POINT {
      x: desktop.x - output.bounds.left,
      y: desktop.y - output.bounds.top,
    })
  });

  if let Some(point) = wallpaper {
    points.push(point);
  }

  // Taskbar: the strip of the monitor below the work area, if any.
  let taskbar_inside = monitor.work_area.bottom < monitor.bounds.bottom;
  let taskbar = taskbar_inside.then_some(POINT {
    x: (monitor.bounds.left + monitor.bounds.right) / 2
      - output.bounds.left,
    y: monitor.bounds.bottom - 20 - output.bounds.top,
  });
  if let Some(point) = taskbar {
    points.push(point);
  }

  let (image_width, image_height) = image.size();
  points.retain(|point| {
    point.x >= 0
      && point.y >= 0
      && u32::try_from(point.x).is_ok_and(|x| x < image_width)
      && u32::try_from(point.y).is_ok_and(|y| y < image_height)
  });

  let colors = read_back(device, context, image.texture(), &points)?;
  let color_at = |wanted: POINT| {
    points
      .iter()
      .position(|point| *point == wanted)
      .and_then(|index| colors.get(index))
      .map(|(r, g, b)| json!([r, g, b]))
  };

  let wallpaper_rgb = wallpaper.and_then(color_at);
  let taskbar_rgb = taskbar.and_then(color_at);

  Ok(json!({
    "wallpaper_rgb": wallpaper_rgb,
    "taskbar_inside_capture": taskbar_inside,
    "taskbar_rgb": taskbar_rgb,
    "cursor_baked_in": false,
    "cursor_basis": "desktop duplication delivers the pointer separately \
                     from the desktop image",
    "notifications": "not_identifiable_from_pixels",
    "other_apps": "not_identifiable_from_pixels",
    "wallpaper_motion": "not_observed_single_capture",
  }))
}

/// Reads a small staging texture holding one pixel per point.
///
/// Used only for verification; it is never part of the normal switch path.
fn read_back(
  device: &ID3D11Device,
  context: &ID3D11DeviceContext,
  source: &ID3D11Texture2D,
  points: &[POINT],
) -> Result<Vec<(u8, u8, u8)>> {
  if points.is_empty() {
    return Ok(Vec::new());
  }

  let width = u32::try_from(points.len()).context("sample count")?;
  let desc = D3D11_TEXTURE2D_DESC {
    Width: width,
    Height: 1,
    MipLevels: 1,
    ArraySize: 1,
    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
    SampleDesc: DXGI_SAMPLE_DESC {
      Count: 1,
      Quality: 0,
    },
    Usage: D3D11_USAGE_STAGING,
    BindFlags: 0,
    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0.unsigned_abs(),
    MiscFlags: 0,
  };

  let mut staging: Option<ID3D11Texture2D> = None;
  // SAFETY: `desc` is valid, no initial data is needed for a staging
  // texture and `staging` is a valid out-pointer.
  unsafe { device.CreateTexture2D(&desc, None, Some(&raw mut staging)) }
    .context("create the sample staging texture")?;
  let staging = staging.ok_or_else(|| {
    anyhow!("CreateTexture2D returned no staging texture")
  })?;

  for (index, point) in points.iter().enumerate() {
    ensure!(
      point.x >= 0 && point.y >= 0,
      "sample point {point:?} is outside the surface"
    );

    let left = u32::try_from(point.x)?;
    let top = u32::try_from(point.y)?;
    let source_box = D3D11_BOX {
      left,
      top,
      front: 0,
      right: left + 1,
      bottom: top + 1,
      back: 1,
    };
    let destination = u32::try_from(index)?;

    // SAFETY: The staging texture is one row of `width` pixels, the
    // destination column is inside it and the 1x1 source box is validated
    // against the source texture by the caller.
    unsafe {
      context.CopySubresourceRegion(
        &staging,
        0,
        destination,
        0,
        0,
        source,
        0,
        Some(&raw const source_box),
      )
    };
  }

  let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
  // SAFETY: The staging texture is alive and `mapped` is a valid
  // out-pointer. Mapping a staging texture for read is allowed.
  unsafe {
    context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
  }
  .context("map the sample staging texture")?;

  // SAFETY: The mapped row holds `points.len()` BGRA pixels and stays
  // valid until `Unmap`.
  let bytes = unsafe {
    std::slice::from_raw_parts(mapped.pData.cast::<u8>(), points.len() * 4)
  };
  let colors = bytes
    .as_chunks::<4>()
    .0
    .iter()
    .map(|pixel| (pixel[2], pixel[1], pixel[0]))
    .collect();

  // SAFETY: Balanced with the successful `Map` above.
  unsafe { context.Unmap(&staging, 0) };

  Ok(colors)
}

/// Newest DirectComposition device interface the runtime exposes.
///
/// The probe prefers the newest interface but only uses methods that the
/// obtained interface really provides: `CreateSurfaceFactory` exists from
/// `IDCompositionDevice2` on, while the base interface can only present a
/// composition swap chain.
enum CompositionDevice {
  /// `IDCompositionDevice3`.
  V3(IDCompositionDevice3),
  /// `IDCompositionDevice2`.
  V2(IDCompositionDevice2),
  /// Base `IDCompositionDevice`, which has no surface factory.
  V1,
}

impl CompositionDevice {
  /// Queries the newest available interface of `device`.
  fn query(device: &IDCompositionDevice) -> Self {
    if let Ok(device) = device.cast::<IDCompositionDevice3>() {
      Self::V3(device)
    } else if let Ok(device) = device.cast::<IDCompositionDevice2>() {
      Self::V2(device)
    } else {
      Self::V1
    }
  }

  /// Name of the obtained interface for the report.
  const fn name(&self) -> &'static str {
    match self {
      Self::V3(_) => "IDCompositionDevice3",
      Self::V2(_) => "IDCompositionDevice2",
      Self::V1 => "IDCompositionDevice",
    }
  }

  /// Creates a surface factory on `d3d_device`.
  ///
  /// Returns `None` for the base interface, which has no
  /// `CreateSurfaceFactory`.
  fn create_surface_factory(
    &self,
    d3d_device: &ID3D11Device,
  ) -> Option<windows::core::Result<IDCompositionSurfaceFactory>> {
    match self {
      // SAFETY: Both devices are alive; the factory is created on the
      // capture device.
      Self::V3(device) => {
        Some(unsafe { device.CreateSurfaceFactory(d3d_device) })
      }
      Self::V2(device) => {
        Some(unsafe { device.CreateSurfaceFactory(d3d_device) })
      }
      Self::V1 => None,
    }
  }
}

/// Resource a visual presents.
enum Content {
  /// Composition surface backed by the capture device.
  Surface(IDCompositionSurface),
  /// Composition swap chain drawn by the capture device.
  SwapChain(IDXGISwapChain1),
}

/// Result of one presented frame.
struct DrawnPresentation {
  /// Time spent copying the image into the presented resource.
  copy_ms: f64,
  /// Time spent in the marker readback (part of the present).
  readback_ms: f64,
  /// Marker colors read back from the presented resource.
  marker_colors: Vec<(u8, u8, u8)>,
  /// Time of the `Commit` (surface) or `Present` (swap chain) call.
  submit_ms: f64,
}

/// Probe-owned overlay presenting a captured image.
///
/// The device interface is queried newest-first. A surface factory backed
/// by the capture device is used when the interface provides one;
/// otherwise the image is presented through a composition swap chain drawn
/// by the capture device. Both paths keep the GPU copy on the capture
/// device's immediate context. The window and every COM object are created
/// and destroyed on the calling thread.
struct PresentationHost {
  /// Topmost, click-through, non-activating popup.
  window: HWND,
  /// DirectComposition device of the overlay.
  device: IDCompositionDevice,
  /// Composition target bound to `window`.
  target: IDCompositionTarget,
  /// Root visual.
  root: IDCompositionVisual,
  /// Visual presenting `content`.
  visual: IDCompositionVisual,
  /// Presented resource.
  content: Content,
  /// Name of the obtained DirectComposition device interface.
  interface: &'static str,
  /// Why the surface path was abandoned, when it was tried and failed.
  surface_fallback: Option<String>,
  /// Full-surface update rectangle.
  update: RECT,
  /// Width of the presented area.
  width: u32,
  /// Height of the presented area.
  height: u32,
}

/// Inputs shared by both presentation paths.
struct PresentRequest<'a> {
  /// Capture device that owns the immediate context.
  device: &'a ID3D11Device,
  /// Immediate context of `device`.
  context: &'a ID3D11DeviceContext,
  /// Private copy of the captured desktop.
  image: &'a CapturedImage,
  /// Rectangle of `image` to present, in image coordinates.
  source: RECT,
  /// Pixels to read back from the presented resource.
  readback: &'a [POINT],
  /// Optional solid block painted over the image.
  highlight: Option<(RECT, (u8, u8, u8))>,
  /// Monotonic clock of the measurements.
  qpc: &'a Qpc,
}

/// Readback of one presented frame before submission.
struct SurfaceReadback {
  /// Colors in readback order.
  colors: Vec<(u8, u8, u8)>,
  /// Time spent copying the image and the highlight.
  copy_ms: f64,
  /// Time spent reading the pixels back.
  readback_ms: f64,
}

impl PresentationHost {
  /// Creates the overlay window and its composition tree over `area`.
  ///
  /// # Errors
  ///
  /// Returns an error when the window class cannot be registered, the
  /// window cannot be created or DirectComposition cannot be initialized.
  fn create(area: RECT, d3d_device: &ID3D11Device) -> Result<Self> {
    register_overlay_class()?;

    let width =
      u32::try_from(area.right - area.left).context("overlay width")?;
    let height =
      u32::try_from(area.bottom - area.top).context("overlay height")?;
    ensure!(width > 0 && height > 0, "overlay has an empty area");

    let window = {
      // SAFETY: The module instance belongs to this process, the class was
      // registered above and every handle stays on this thread.
      unsafe {
        let instance =
          GetModuleHandleW(None).context("GetModuleHandleW")?;
        CreateWindowExW(
          WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_NOACTIVATE
            | WS_EX_TOOLWINDOW
            | WS_EX_TOPMOST
            | WS_EX_NOREDIRECTIONBITMAP,
          OVERLAY_CLASS,
          w!("wa2-c1-overlay"),
          WS_POPUP | WS_VISIBLE,
          area.left,
          area.top,
          i32::try_from(width).unwrap_or(i32::MAX),
          i32::try_from(height).unwrap_or(i32::MAX),
          None,
          None,
          instance,
          None,
        )
      }
    };

    if window.0 == 0 {
      bail!(
        "CreateWindowExW(c1 overlay): {}",
        windows::core::Error::from_win32()
      );
    }

    let setup = (|| -> Result<Self> {
      // SAFETY: `window` was created above on this thread; the
      // DirectComposition objects are created and used on the same thread.
      unsafe {
        let _ =
          SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA);
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);

        let device: IDCompositionDevice =
          DCompositionCreateDevice(None)
            .context("create DirectComposition device")?;
        let available = CompositionDevice::query(&device);
        let interface = available.name();

        let target = device
          .CreateTargetForHwnd(window, BOOL::from(true))
          .context("bind composition target")?;
        let root =
          device.CreateVisual().context("create composition root")?;
        target.SetRoot(&root).context("set composition root")?;
        let visual =
          device.CreateVisual().context("create content visual")?;
        root
          .AddVisual(&visual, BOOL::from(false), None)
          .context("attach content visual")?;

        // Prefer the surface path when the interface provides a factory,
        // and fall back to a composition swap chain on any failure so the
        // overlay also works with the base interface.
        let mut surface_fallback = None;
        let content = match available.create_surface_factory(d3d_device) {
          Some(factory) => {
            let surface = factory.and_then(|factory| {
              factory.CreateSurface(
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_ALPHA_MODE_IGNORE,
              )
            });

            match surface {
              Ok(surface) => Content::Surface(surface),
              Err(error) => {
                surface_fallback = Some(format!("surface: {error}"));
                Content::SwapChain(create_swap_chain(
                  d3d_device, width, height,
                )?)
              }
            }
          }
          None => Content::SwapChain(create_swap_chain(
            d3d_device, width, height,
          )?),
        };

        match &content {
          Content::Surface(surface) => visual.SetContent(surface),
          Content::SwapChain(chain) => visual.SetContent(chain),
        }
        .context("set visual content")?;
        device.Commit().context("commit composition tree")?;

        Ok(Self {
          window,
          device,
          target,
          root,
          visual,
          content,
          interface,
          surface_fallback,
          update: RECT {
            left: 0,
            top: 0,
            right: i32::try_from(width).unwrap_or(i32::MAX),
            bottom: i32::try_from(height).unwrap_or(i32::MAX),
          },
          width,
          height,
        })
      }
    })();

    if setup.is_err() {
      // SAFETY: The window was created above on this thread and is
      // destroyed once.
      unsafe {
        let _ = DestroyWindow(window);
      }
    }

    setup
  }

  /// Bytes held by the presented resource (two buffers for a flip swap
  /// chain).
  fn bytes(&self) -> u64 {
    let one = u64::from(self.width) * u64::from(self.height) * 4;
    match self.content {
      Content::Surface(_) => one,
      Content::SwapChain(_) => one.saturating_mul(2),
    }
  }

  /// Name of the presented resource for the report.
  const fn content_name(&self) -> &'static str {
    match self.content {
      Content::Surface(_) => "dcomp_surface",
      Content::SwapChain(_) => "composition_swap_chain",
    }
  }

  /// Name of the obtained DirectComposition device interface.
  const fn interface(&self) -> &'static str {
    self.interface
  }

  /// Why the surface path was abandoned, if it was.
  fn surface_fallback(&self) -> Option<String> {
    self.surface_fallback.clone()
  }

  /// Copies `source` of `image` into the presented resource, reads marker
  /// pixels back and submits the frame.
  fn draw(
    &self,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    image: &CapturedImage,
    source: RECT,
    markers: &[Marker],
    qpc: &Qpc,
  ) -> Result<DrawnPresentation> {
    let readback: Vec<POINT> =
      markers.iter().map(|marker| marker.surface).collect();

    self.present(&PresentRequest {
      device,
      context,
      image,
      source,
      readback: &readback,
      highlight: None,
      qpc,
    })
  }

  /// Copies `source` of `image` into the presented resource, optionally
  /// paints one solid block, reads `readback` pixels back and submits the
  /// frame.
  fn present(
    &self,
    request: &PresentRequest<'_>,
  ) -> Result<DrawnPresentation> {
    let (image_width, image_height) = request.image.size();
    ensure!(
      request.source.left >= 0
        && request.source.top >= 0
        && i64::from(request.source.right) <= i64::from(image_width)
        && i64::from(request.source.bottom) <= i64::from(image_height),
      "presentation source {:?} exceeds the \
       {image_width}x{image_height} image",
      request.source
    );

    match &self.content {
      Content::Surface(surface) => self.present_surface(surface, request),
      Content::SwapChain(chain) => self.present_swap_chain(chain, request),
    }
  }

  /// Presents through a composition surface (requires
  /// `CreateSurfaceFactory`).
  fn present_surface(
    &self,
    surface: &IDCompositionSurface,
    request: &PresentRequest<'_>,
  ) -> Result<DrawnPresentation> {
    let qpc = request.qpc;
    let mut offset = POINT::default();
    // SAFETY: The surface is alive and `offset` is a valid out-pointer.
    let texture: ID3D11Texture2D = unsafe {
      surface.BeginDraw(Some(&raw const self.update), &raw mut offset)
    }
    .context("BeginDraw the presentation surface")?;

    let drawn = (|| -> Result<SurfaceReadback> {
      let copy_start = qpc.now();
      copy_image(
        request.context,
        &texture,
        offset,
        request.image,
        request.source,
      )?;
      if let Some((rect, rgb)) = request.highlight {
        copy_highlight(
          request.device,
          request.context,
          &texture,
          offset,
          rect,
          rgb,
        )?;
      }
      let copy_ms = qpc.elapsed_ms(copy_start);

      let readback_start = qpc.now();
      let points = offset_points(request.readback, offset);
      let colors =
        read_back(request.device, request.context, &texture, &points)?;
      let readback_ms = qpc.elapsed_ms(readback_start);

      Ok(SurfaceReadback {
        colors,
        copy_ms,
        readback_ms,
      })
    })();

    // SAFETY: Balanced with the successful `BeginDraw` above.
    let end = unsafe { surface.EndDraw() };
    let readback = match drawn {
      Ok(values) => {
        end.context("EndDraw the presentation surface")?;
        values
      }
      Err(error) => {
        let _ = end;
        return Err(error);
      }
    };

    let submit_start = qpc.now();
    // SAFETY: The device is alive.
    unsafe { self.device.Commit() }.context("commit the presentation")?;
    let submit_ms = qpc.elapsed_ms(submit_start);

    Ok(DrawnPresentation {
      copy_ms: readback.copy_ms,
      readback_ms: readback.readback_ms,
      marker_colors: readback.colors,
      submit_ms,
    })
  }

  /// Presents through a composition swap chain (works with the base
  /// interface).
  fn present_swap_chain(
    &self,
    chain: &IDXGISwapChain1,
    request: &PresentRequest<'_>,
  ) -> Result<DrawnPresentation> {
    let qpc = request.qpc;
    // SAFETY: The swap chain is alive and buffer 0 exists.
    let buffer: ID3D11Texture2D = unsafe { chain.GetBuffer(0) }
      .context("GetBuffer of the composition swap chain")?;
    let origin = POINT { x: 0, y: 0 };

    let copy_start = qpc.now();
    copy_image(
      request.context,
      &buffer,
      origin,
      request.image,
      request.source,
    )?;
    if let Some((rect, rgb)) = request.highlight {
      copy_highlight(
        request.device,
        request.context,
        &buffer,
        origin,
        rect,
        rgb,
      )?;
    }
    let copy_ms = qpc.elapsed_ms(copy_start);

    let readback_start = qpc.now();
    let marker_colors = read_back(
      request.device,
      request.context,
      &buffer,
      request.readback,
    )?;
    let readback_ms = qpc.elapsed_ms(readback_start);

    let submit_start = qpc.now();
    // SAFETY: The swap chain is alive; exactly one frame is presented and
    // paced at the compositor's refresh.
    unsafe { chain.Present(1, 0) }
      .ok()
      .context("Present the composition swap chain")?;
    let submit_ms = qpc.elapsed_ms(submit_start);

    Ok(DrawnPresentation {
      copy_ms,
      readback_ms,
      marker_colors,
      submit_ms,
    })
  }
}

impl Drop for PresentationHost {
  /// Detaches the visuals and destroys the window on the owner thread.
  fn drop(&mut self) {
    // SAFETY: The visual, root, target and device are alive; teardown
    // errors cannot fail a `Drop`.
    unsafe {
      if let Err(error) = self.visual.SetContent(None) {
        eprintln!("wa2: clear the C1 presentation content: {error}");
      }
      if let Err(error) = self.root.RemoveAllVisuals() {
        eprintln!("wa2: remove the C1 visuals: {error}");
      }
      if let Err(error) = self.target.SetRoot(None) {
        eprintln!("wa2: detach the C1 composition target: {error}");
      }
      let _ = self.device.Commit();
    }

    // SAFETY: The window was created on this thread and is destroyed once.
    if let Err(error) = unsafe { DestroyWindow(self.window) } {
      eprintln!("wa2: destroy the C1 overlay window: {error}");
    }
  }
}

/// Creates a composition swap chain on the capture device.
fn create_swap_chain(
  device: &ID3D11Device,
  width: u32,
  height: u32,
) -> Result<IDXGISwapChain1> {
  let dxgi_device: IDXGIDevice =
    device.cast().context("query IDXGIDevice")?;
  // SAFETY: The DXGI device is alive; the adapter and factory are owned
  // COM interfaces.
  let adapter =
    unsafe { dxgi_device.GetAdapter() }.context("get the DXGI adapter")?;
  let factory: IDXGIFactory2 =
    unsafe { adapter.GetParent() }.context("get IDXGIFactory2")?;

  let desc = DXGI_SWAP_CHAIN_DESC1 {
    Width: width,
    Height: height,
    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
    Stereo: BOOL::from(false),
    SampleDesc: DXGI_SAMPLE_DESC {
      Count: 1,
      Quality: 0,
    },
    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
    BufferCount: 2,
    Scaling: DXGI_SCALING_STRETCH,
    SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
    Flags: 0,
  };

  // SAFETY: The device and descriptor are valid; a composition swap chain
  // is not restricted to an output.
  unsafe {
    factory.CreateSwapChainForComposition(
      &dxgi_device,
      &raw const desc,
      None,
    )
  }
  .context("create the composition swap chain")
}

/// Copies `source` of `image` into `destination` at `offset`.
fn copy_image(
  context: &ID3D11DeviceContext,
  destination: &ID3D11Texture2D,
  offset: POINT,
  image: &CapturedImage,
  source: RECT,
) -> Result<()> {
  let destination_x = u32::try_from(offset.x)?;
  let destination_y = u32::try_from(offset.y)?;
  let source_box = D3D11_BOX {
    left: u32::try_from(source.left)?,
    top: u32::try_from(source.top)?,
    front: 0,
    right: u32::try_from(source.right)?,
    bottom: u32::try_from(source.bottom)?,
    back: 1,
  };

  // SAFETY: Both textures are alive, the source box lies inside the image
  // (validated by the caller) and the destination area is at least the box
  // size.
  unsafe {
    context.CopySubresourceRegion(
      destination,
      0,
      destination_x,
      destination_y,
      0,
      image.texture(),
      0,
      Some(&raw const source_box),
    )
  };

  Ok(())
}

/// Copies a solid color block into `destination` at `offset + rect`.
fn copy_highlight(
  device: &ID3D11Device,
  context: &ID3D11DeviceContext,
  destination: &ID3D11Texture2D,
  offset: POINT,
  rect: RECT,
  rgb: (u8, u8, u8),
) -> Result<()> {
  let width = u32::try_from(rect.right - rect.left)?;
  let height = u32::try_from(rect.bottom - rect.top)?;
  let solid = solid_texture(device, width, height, rgb)?;
  let destination_x = u32::try_from(offset.x.saturating_add(rect.left))?;
  let destination_y = u32::try_from(offset.y.saturating_add(rect.top))?;

  // SAFETY: The destination is alive and the solid texture has exactly the
  // size of the copied block.
  unsafe {
    context.CopySubresourceRegion(
      destination,
      0,
      destination_x,
      destination_y,
      0,
      &solid,
      0,
      None,
    )
  };

  Ok(())
}

/// Translates points by `offset`.
fn offset_points(points: &[POINT], offset: POINT) -> Vec<POINT> {
  points
    .iter()
    .map(|point| POINT {
      x: point.x + offset.x,
      y: point.y + offset.y,
    })
    .collect()
}

/// Creates a solid BGRA texture with initial data.
fn solid_texture(
  device: &ID3D11Device,
  width: u32,
  height: u32,
  rgb: (u8, u8, u8),
) -> Result<ID3D11Texture2D> {
  let pixel = [rgb.2, rgb.1, rgb.0, 255_u8];
  let length = usize::try_from(width)?
    .saturating_mul(usize::try_from(height)?)
    .saturating_mul(4);
  let pixels: Vec<u8> =
    pixel.iter().copied().cycle().take(length).collect();

  let data = D3D11_SUBRESOURCE_DATA {
    pSysMem: pixels.as_ptr().cast(),
    SysMemPitch: width.saturating_mul(4),
    SysMemSlicePitch: 0,
  };
  let desc = D3D11_TEXTURE2D_DESC {
    Width: width,
    Height: height,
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

  let mut texture: Option<ID3D11Texture2D> = None;
  // SAFETY: `desc` and `data` are valid for the call and `pixels` outlives
  // it; `texture` is a valid out-pointer.
  unsafe {
    device.CreateTexture2D(
      &desc,
      Some(&raw const data),
      Some(&raw mut texture),
    )
  }
  .context("create the solid marker texture")?;

  texture
    .ok_or_else(|| anyhow!("CreateTexture2D returned no marker texture"))
}

/// Checks whether a later capture contains the presentation overlay.
///
/// Presents the captured image again with a cyan block, waits for a
/// composition, then captures the block back. Returns `Some(true)` when
/// the block is visible in the capture (the overlay is part of the
/// flattened desktop), `Some(false)` when the captured pixel differs, and
/// `None` when no frame arrived in time.
fn check_overlay_duplication(
  session: &mut DesktopDuplication,
  host: &PresentationHost,
  area: RECT,
  image: &CapturedImage,
  qpc: &Qpc,
) -> Result<Option<bool>> {
  let device = session
    .device()
    .cloned()
    .ok_or_else(|| anyhow!("capture session is not open"))?;
  let context = session
    .context()
    .cloned()
    .ok_or_else(|| anyhow!("capture session is not open"))?;
  let output = *session
    .output()
    .ok_or_else(|| anyhow!("capture session has no output metadata"))?;

  let marker = RECT {
    left: 8,
    top: 8,
    right: 24,
    bottom: 24,
  };
  let rgb = (0_u8, 255_u8, 255_u8);
  let source =
    translate_rect(area, -output.bounds.left, -output.bounds.top);
  host.present(&PresentRequest {
    device: &device,
    context: &context,
    image,
    source,
    readback: &[],
    highlight: Some((marker, rgb)),
    qpc,
  })?;

  // SAFETY: `DwmFlush` has no preconditions.
  let _ = unsafe { DwmFlush() };
  let _ = compose::pump_for(Duration::from_millis(40));

  let tag = SwitchTag::new(2, session.generation());
  let deadline = Instant::now() + OVERLAY_CHECK_TIMEOUT;
  let point = POINT {
    x: area.left + (marker.left + marker.right) / 2 - output.bounds.left,
    y: area.top + (marker.top + marker.bottom) / 2 - output.bounds.top,
  };

  loop {
    if compose::pump_messages() {
      return Ok(None);
    }

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
      return Ok(None);
    }

    match session.acquire(tag, remaining.min(ACQUIRE_SLICE))? {
      Acquisition::Frame(mut frame) => {
        let rect = RECT {
          left: point.x,
          top: point.y,
          right: point.x + 1,
          bottom: point.y + 1,
        };
        let copy = frame.copy(rect)?;
        drop(frame);

        let colors = read_back(
          &device,
          &context,
          copy.texture(),
          &[POINT { x: 0, y: 0 }],
        )?;
        let actual = colors.first().copied().unwrap_or((0, 0, 0));

        return Ok(Some(close_color(actual, rgb, MARKER_TOLERANCE)));
      }
      Acquisition::Timeout | Acquisition::Skipped(_) => {}
    }
  }
}

/// Registers the overlay window class once per process.
fn register_overlay_class() -> Result<()> {
  if OVERLAY_REGISTERED.load(Ordering::Acquire) {
    return Ok(());
  }

  // SAFETY: The class is registered with the module instance of this
  // process and the window procedure has the required signature.
  unsafe {
    let instance = GetModuleHandleW(None).context("GetModuleHandleW")?;
    let class = WNDCLASSW {
      lpszClassName: OVERLAY_CLASS,
      lpfnWndProc: Some(overlay_proc),
      hInstance: instance.into(),
      ..WNDCLASSW::default()
    };
    if RegisterClassW(&raw const class) == 0 {
      bail!(
        "RegisterClassW(c1 overlay): {}",
        windows::core::Error::from_win32()
      );
    }
  }

  OVERLAY_REGISTERED.store(true, Ordering::Release);
  Ok(())
}

/// Window procedure of the C1 overlay.
///
/// The window never paints and answers hit tests with `HTTRANSPARENT`, so
/// it cannot intercept input.
unsafe extern "system" fn overlay_proc(
  window: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match message {
    WM_PAINT => {
      // Validate the update region even though nothing is painted.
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

#[cfg(test)]
mod tests {
  use super::*;

  /// Builds a rectangle.
  fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
      left,
      top,
      right,
      bottom,
    }
  }

  /// Builds one fixture rectangle at `index`.
  fn fixture(index: i32) -> RECT {
    rect(200 * index, 50, 200 * index + 180, 260)
  }

  #[test]
  fn checkerboard_matches_the_painted_scene() {
    assert_eq!(checker_rgb(0, 0), fixtures::CHECKER_LIGHT);
    assert_eq!(
      checker_rgb(fixtures::CHECKER_SIZE, 0),
      fixtures::CHECKER_DARK
    );
    assert_eq!(
      checker_rgb(0, fixtures::CHECKER_SIZE),
      fixtures::CHECKER_DARK
    );
    assert_eq!(
      checker_rgb(fixtures::CHECKER_SIZE, fixtures::CHECKER_SIZE),
      fixtures::CHECKER_LIGHT
    );
  }

  #[test]
  fn colors_match_within_tolerance() {
    assert!(close_color((10, 20, 30), (10, 20, 30), 0));
    assert!(close_color((18, 20, 30), (10, 20, 30), 8));
    assert!(!close_color((19, 20, 30), (10, 20, 30), 8));
    assert!(!close_color((10, 20, 30), (30, 20, 10), 8));
  }

  #[test]
  fn translation_keeps_size_and_saturates() {
    assert_eq!(
      translate_rect(rect(10, 20, 110, 220), -5, 7),
      rect(5, 27, 105, 227)
    );
    assert_eq!(
      translate_rect(rect(i32::MIN, 0, 0, 10), -1, 0),
      rect(i32::MIN, 0, -1, 10)
    );
  }

  #[test]
  fn markers_are_inside_the_test_area() {
    let area = rect(0, 0, 1280, 720);
    let fixtures = [fixture(0), fixture(1)];
    let markers = marker_points(&fixtures, area);

    assert!(!markers.is_empty());
    for marker in &markers {
      assert!(rect_contains(area, marker.surface));
    }
  }

  #[test]
  fn markers_are_translated_to_surface_coordinates() {
    let area = rect(100, 50, 1380, 770);
    let markers = marker_points(&[rect(200, 100, 380, 310)], area);

    assert!(!markers.is_empty());
    for marker in &markers {
      assert!((0..1280).contains(&marker.surface.x));
      assert!((0..720).contains(&marker.surface.y));
    }
  }

  #[test]
  fn markers_skip_fixtures_outside_the_area() {
    let area = rect(0, 0, 100, 100);
    let markers = marker_points(&[rect(200, 200, 380, 410)], area);

    assert!(markers.is_empty());
  }

  #[test]
  fn marker_comparison_counts_matches_and_reports_mismatches() {
    let markers = vec![
      Marker {
        surface: POINT { x: 1, y: 2 },
        expected: (10, 20, 30),
        label: "patch",
        fixture: 0,
      },
      Marker {
        surface: POINT { x: 3, y: 4 },
        expected: (40, 50, 60),
        label: "frame",
        fixture: 1,
      },
    ];
    let check = compare_markers(&markers, &[(10, 20, 30), (200, 50, 60)]);

    assert_eq!(check.checked, 2);
    assert_eq!(check.matched, 1);
    assert!(!check.covered());
    assert_eq!(check.mismatches.len(), 1);
    assert_eq!(check.mismatches[0]["label"], "frame");

    let check = compare_markers(&markers, &[(10, 20, 30), (40, 50, 60)]);
    assert!(check.covered());
  }

  #[test]
  fn empty_marker_sets_never_count_as_covered() {
    let check = compare_markers(&[], &[]);
    assert!(!check.covered());
  }
}
