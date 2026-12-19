//! Shared fixture scene and fixture windows.
//!
//! The fixture scene is the visual reference of the probe: a checkerboard
//! background with a workspace ID, static color patches, crisp 1 px edges,
//! fine monospace text, a phase counter that changes every
//! [`PHASE_INTERVAL_MS`] and an obstruction patch near the window edge.
//! The same painting is used by the helper-owned foreign windows and by
//! any same-process fixture, so comparisons see identical content.
//!
//! Fixture windows are controlled with messages ([`WM_FIXTURE_MOVE`],
//! [`WM_FIXTURE_HIDE`], ...) rather than by touching their styles, which
//! keeps the probe free of foreign style changes. One fixture can be
//! created with a non-zero `slow_ms`: it then defers the application of
//! move requests by that delay while its message loop stays responsive
//! (see [`FixtureConfig::slow_ms`]).

use std::{
  cell::Cell,
  ffi::c_void,
  sync::atomic::{AtomicBool, Ordering},
};

use windows::{
  core::{w, PCWSTR},
  Win32::{
    Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{
      BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, EndPaint,
      FillRect, InvalidateRect, SelectObject, SetBkMode, SetTextColor,
      TextOutW, UpdateWindow, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
      DEFAULT_PITCH, DEFAULT_QUALITY, FF_DONTCARE, HDC, HGDIOBJ,
      OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows,
      GetClassNameW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect,
      GetWindowThreadProcessId, KillTimer, PostMessageW, PostQuitMessage,
      RegisterClassW, SetTimer, SetWindowLongPtrW, SetWindowPos,
      ShowWindow, GWLP_USERDATA, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE,
      SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE,
      WINDOWPOS, WM_APP, WM_DESTROY, WM_ERASEBKGND, WM_NCCREATE,
      WM_NCDESTROY, WM_PAINT, WM_TIMER, WM_WINDOWPOSCHANGING, WNDCLASSW,
      WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
    },
  },
};

/// Window class name of fixture windows, as a Rust string.
pub const FIXTURE_CLASS_NAME: &str = "GlideWMWorkspaceFixtureV2";

/// Window class of fixture windows.
pub const FIXTURE_CLASS: PCWSTR = w!("GlideWMWorkspaceFixtureV2");

/// Interval at which the phase counter advances, in milliseconds.
pub const PHASE_INTERVAL_MS: u32 = 120;

/// Timer that advances the phase counter.
pub const PHASE_TIMER_ID: usize = 1;

/// Timer that applies a deferred (slow) move.
pub const SLOW_TIMER_ID: usize = 2;

/// Fixture message: hide the window.
pub const WM_FIXTURE_HIDE: u32 = WM_APP + 1;

/// Fixture message: show the window without activating it.
pub const WM_FIXTURE_SHOW: u32 = WM_APP + 2;

/// Fixture message: destroy the window.
pub const WM_FIXTURE_QUIT: u32 = WM_APP + 3;

/// Fixture message: move the window. `wparam` is x, `lparam` is y.
pub const WM_FIXTURE_MOVE: u32 = WM_APP + 4;

/// Fixture message: start deferring move requests (armed by the helper
/// after creation, so the initial placement is never delayed).
pub const WM_FIXTURE_ARM_SLOW: u32 = WM_APP + 5;

/// Light checkerboard color.
pub const CHECKER_LIGHT: (u8, u8, u8) = (232, 232, 232);

/// Dark checkerboard color.
pub const CHECKER_DARK: (u8, u8, u8) = (54, 54, 54);

/// Size of one checkerboard square, in pixels.
pub const CHECKER_SIZE: i32 = 24;

/// Header panel color.
pub const HEADER_RGB: (u8, u8, u8) = (24, 26, 32);

/// Static color patch.
pub const PATCH_RGB: (u8, u8, u8) = (214, 86, 40);

/// Window frame color.
pub const FRAME_RGB: (u8, u8, u8) = (0, 200, 120);

/// Text color.
pub const TEXT_RGB: (u8, u8, u8) = (235, 235, 235);

/// Obstruction patch color near the window edge.
pub const OBSTRUCTION_RGB: (u8, u8, u8) = (255, 0, 255);

/// Marker colors, indexed by phase.
pub const PHASE_RGB: [(u8, u8, u8); 4] =
  [(230, 40, 40), (40, 200, 80), (50, 90, 230), (240, 210, 40)];

/// Width of the fixed test area when it fits on the primary monitor.
pub const TEST_AREA_WIDTH: i32 = 1280;

/// Height of the fixed test area when it fits on the primary monitor.
pub const TEST_AREA_HEIGHT: i32 = 720;

/// Converts an RGB triple into a `COLORREF` value.
#[must_use]
pub const fn colorref(rgb: (u8, u8, u8)) -> u32 {
  rgb.0 as u32 | (rgb.1 as u32) << 8 | (rgb.2 as u32) << 16
}

/// Marker color for a phase.
#[must_use]
pub const fn phase_rgb(phase: u32) -> (u8, u8, u8) {
  PHASE_RGB[phase as usize % PHASE_RGB.len()]
}

/// Title of a fixture window.
///
/// Titles identify a window without touching its style:
/// `wa2-fixture-ws<workspace>-i<index>[-slow]`.
#[must_use]
pub fn fixture_title(workspace: u32, index: u32, slow: bool) -> String {
  format!(
    "wa2-fixture-ws{workspace}-i{index}{}",
    if slow { "-slow" } else { "" }
  )
}

/// Area the probe places its test windows in.
///
/// The area is centered on the primary monitor and limited to
/// [`TEST_AREA_WIDTH`] x [`TEST_AREA_HEIGHT`]. With `fullscreen` the whole
/// primary monitor is returned; full-screen overlays are opt-in only.
///
/// # Errors
///
/// Returns an error when the primary monitor reports no usable size.
pub fn test_area(fullscreen: bool) -> anyhow::Result<RECT> {
  // SAFETY: `GetSystemMetrics` has no preconditions.
  let (width, height) = unsafe {
    (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
  };
  anyhow::ensure!(
    width > 0 && height > 0,
    "primary monitor has no usable size: {width}x{height}"
  );

  let monitor = RECT {
    left: 0,
    top: 0,
    right: width,
    bottom: height,
  };

  if fullscreen {
    return Ok(monitor);
  }

  let area_width = TEST_AREA_WIDTH.min(width);
  let area_height = TEST_AREA_HEIGHT.min(height);
  let left = (width - area_width) / 2;
  let top = (height - area_height) / 2;

  Ok(RECT {
    left,
    top,
    right: left + area_width,
    bottom: top + area_height,
  })
}

/// Configuration of one fixture window.
#[derive(Clone, Copy, Debug)]
pub struct FixtureConfig {
  /// Window rectangle in virtual-screen coordinates.
  pub rect: RECT,
  /// Workspace the fixture belongs to (painted as the workspace ID).
  pub workspace: u32,
  /// Index of the fixture inside its workspace.
  pub index: u32,
  /// Delay applied to move requests, in milliseconds.
  ///
  /// With a non-zero value the window suppresses each requested move,
  /// remembers it and applies it from a timer after the delay. The
  /// message loop keeps processing messages in the meantime, so only
  /// the window's own movement is slow, not the whole process.
  pub slow_ms: u32,
}

/// State of one fixture window.
struct FixtureState {
  workspace: u32,
  index: u32,
  width: i32,
  height: i32,
  phase: Cell<u32>,
  slow_ms: u32,
  armed: Cell<bool>,
  applying_move: Cell<bool>,
  pending_move: Cell<Option<(i32, i32)>>,
}

/// Whether the fixture window class has been registered in this process.
static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Creates a non-activating tool window painting the fixture scene.
///
/// The window is shown without activation. The caller owns the window and
/// must destroy it on the thread that created it.
///
/// # Errors
///
/// Returns an error when the class cannot be registered or the window
/// cannot be created.
pub fn create_fixture_window(
  config: FixtureConfig,
) -> anyhow::Result<HWND> {
  register_fixture_class()?;

  let width = config.rect.right - config.rect.left;
  let height = config.rect.bottom - config.rect.top;
  anyhow::ensure!(
    width > 0 && height > 0,
    "fixture window has an empty rect: {width}x{height}"
  );

  let title =
    fixture_title(config.workspace, config.index, config.slow_ms > 0);
  let title: Vec<u16> =
    title.encode_utf16().chain(std::iter::once(0)).collect();

  // SAFETY: The module handle belongs to this process, the title is a
  // null-terminated UTF-16 buffer that outlives the call, and all handles
  // are created and released on this thread.
  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| anyhow::anyhow!("GetModuleHandleW: {err}"))?;

    let window = CreateWindowExW(
      WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
      FIXTURE_CLASS,
      PCWSTR(title.as_ptr()),
      WS_POPUP | WS_VISIBLE,
      config.rect.left,
      config.rect.top,
      width,
      height,
      None,
      None,
      instance,
      None,
    );

    if window.0 == 0 {
      return Err(anyhow::anyhow!(
        "CreateWindowExW(fixture) failed: {}",
        windows::core::Error::from_win32()
      ));
    }

    let state = Box::new(FixtureState {
      workspace: config.workspace,
      index: config.index,
      width,
      height,
      phase: Cell::new(0),
      slow_ms: config.slow_ms,
      armed: Cell::new(false),
      applying_move: Cell::new(false),
      pending_move: Cell::new(None),
    });
    SetWindowLongPtrW(
      window,
      GWLP_USERDATA,
      Box::into_raw(state) as isize,
    );

    let _ = SetTimer(window, PHASE_TIMER_ID, PHASE_INTERVAL_MS, None);
    if config.slow_ms > 0 {
      let _ =
        PostMessageW(window, WM_FIXTURE_ARM_SLOW, WPARAM(0), LPARAM(0));
    }

    let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
    let _ = UpdateWindow(window);

    Ok(window)
  }
}

/// Moves a fixture window by posting [`WM_FIXTURE_MOVE`].
///
/// # Errors
///
/// Returns an error when the message cannot be posted (e.g. the window is
/// gone).
pub fn move_fixture(window: HWND, x: i32, y: i32) -> anyhow::Result<()> {
  // SAFETY: Posting a message to a window is safe; a destroyed window
  // makes the call fail without side effects.
  unsafe {
    PostMessageW(
      window,
      WM_FIXTURE_MOVE,
      WPARAM(x as usize),
      LPARAM(y as isize),
    )
  }
  .map_err(|err| anyhow::anyhow!("PostMessageW(WM_FIXTURE_MOVE): {err}"))
}

/// Shows or hides a fixture window without activating it.
///
/// # Errors
///
/// Returns an error when the message cannot be posted.
pub fn set_fixture_visible(
  window: HWND,
  visible: bool,
) -> anyhow::Result<()> {
  let message = if visible {
    WM_FIXTURE_SHOW
  } else {
    WM_FIXTURE_HIDE
  };
  // SAFETY: Posting a message to a window is safe; a destroyed window
  // makes the call fail without side effects.
  unsafe { PostMessageW(window, message, WPARAM(0), LPARAM(0)) }.map_err(
    |err| anyhow::anyhow!("PostMessageW(fixture visibility): {err}"),
  )
}

/// Asks a fixture window to destroy itself.
///
/// # Errors
///
/// Returns an error when the message cannot be posted.
pub fn quit_fixture(window: HWND) -> anyhow::Result<()> {
  // SAFETY: Posting a message to a window is safe; a destroyed window
  // makes the call fail without side effects.
  unsafe { PostMessageW(window, WM_FIXTURE_QUIT, WPARAM(0), LPARAM(0)) }
    .map_err(|err| anyhow::anyhow!("PostMessageW(WM_FIXTURE_QUIT): {err}"))
}

/// Every fixture window in the session, in enumeration order.
#[must_use]
pub fn fixture_windows() -> Vec<HWND> {
  enumerate_fixture_windows(None)
}

/// Fixture windows owned by `process_id`, in enumeration order.
#[must_use]
pub fn fixture_windows_of_process(process_id: u32) -> Vec<HWND> {
  enumerate_fixture_windows(Some(process_id))
}

/// Enumeration state of [`enumerate_fixture_windows`].
struct FixtureSearch {
  process_id: Option<u32>,
  windows: Vec<HWND>,
}

/// Collects fixture windows, optionally filtered by process.
fn enumerate_fixture_windows(process_id: Option<u32>) -> Vec<HWND> {
  let mut context = FixtureSearch {
    process_id,
    windows: Vec::new(),
  };

  // SAFETY: The context outlives the synchronous enumeration and the
  // callback only writes into it.
  unsafe {
    let _ = EnumWindows(
      Some(collect_fixture_window),
      LPARAM((&raw mut context).cast::<c_void>() as isize),
    );
  }

  context.windows
}

/// Callback collecting fixture windows into the [`FixtureSearch`] context.
unsafe extern "system" fn collect_fixture_window(
  window: HWND,
  lparam: LPARAM,
) -> BOOL {
  // SAFETY: `lparam` points to the `FixtureSearch` of the ongoing call.
  let context = &mut *(lparam.0 as *mut FixtureSearch);

  if !has_fixture_class(window) {
    return BOOL::from(true);
  }

  if let Some(expected) = context.process_id {
    let mut process_id = 0_u32;
    GetWindowThreadProcessId(window, Some(&raw mut process_id));
    if process_id != expected {
      return BOOL::from(true);
    }
  }

  context.windows.push(window);
  BOOL::from(true)
}

/// Whether a window uses [`FIXTURE_CLASS`].
fn has_fixture_class(window: HWND) -> bool {
  let mut buffer = [0_u16; 64];

  // SAFETY: The buffer is valid for its whole length.
  let length = unsafe { GetClassNameW(window, &mut buffer) };
  if length <= 0 {
    return false;
  }

  let Ok(length) = usize::try_from(length) else {
    return false;
  };

  let Some(name) = buffer.get(..length) else {
    return false;
  };

  FIXTURE_CLASS_NAME.encode_utf16().eq(name.iter().copied())
}

/// Registers the fixture window class once per process.
fn register_fixture_class() -> anyhow::Result<()> {
  if CLASS_REGISTERED.load(Ordering::Acquire) {
    return Ok(());
  }

  // SAFETY: The class is registered with the module instance of this
  // process and the window procedure has the required signature.
  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| anyhow::anyhow!("GetModuleHandleW: {err}"))?;
    let class = WNDCLASSW {
      lpszClassName: FIXTURE_CLASS,
      lpfnWndProc: Some(fixture_proc),
      hInstance: instance.into(),
      ..Default::default()
    };
    if RegisterClassW(&raw const class) == 0 {
      return Err(anyhow::anyhow!(
        "RegisterClassW(fixture) failed: {}",
        windows::core::Error::from_win32()
      ));
    }
  }

  CLASS_REGISTERED.store(true, Ordering::Release);
  Ok(())
}

/// Returns the state owned by a fixture window.
///
/// # Safety
///
/// The user-data slot must hold a pointer created by
/// [`create_fixture_window`], and the returned reference must not outlive
/// the window (`WM_NCDESTROY` drops the state).
unsafe fn fixture_state(window: HWND) -> Option<&'static FixtureState> {
  let pointer =
    GetWindowLongPtrW(window, GWLP_USERDATA) as *const FixtureState;
  pointer.as_ref()
}

/// Window procedure of fixture windows.
unsafe extern "system" fn fixture_proc(
  window: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match message {
    WM_NCCREATE => {
      // The default procedure stores the window title from the
      // `CREATESTRUCT`; skipping it leaves the title empty.
      DefWindowProcW(window, message, wparam, lparam)
    }
    WM_PAINT => {
      let mut paint = PAINTSTRUCT::default();
      let hdc = BeginPaint(window, &raw mut paint);
      if let Some(state) = fixture_state(window) {
        paint_fixture(
          hdc,
          state.width,
          state.height,
          state.workspace,
          state.index,
          state.phase.get(),
        );
      }
      let _ = EndPaint(window, &raw const paint);
      LRESULT(0)
    }
    WM_ERASEBKGND => LRESULT(1),
    WM_TIMER => {
      if wparam.0 == PHASE_TIMER_ID {
        if let Some(state) = fixture_state(window) {
          state.phase.set(state.phase.get().wrapping_add(1));
        }
        let _ = InvalidateRect(window, None, BOOL::from(false));
        let _ = UpdateWindow(window);
      } else if wparam.0 == SLOW_TIMER_ID {
        let _ = KillTimer(window, SLOW_TIMER_ID);
        if let Some(state) = fixture_state(window) {
          if let Some((x, y)) = state.pending_move.take() {
            apply_move(window, state, x, y);
          }
        }
      }
      LRESULT(0)
    }
    WM_WINDOWPOSCHANGING => {
      if let Some(state) = fixture_state(window) {
        if state.armed.get()
          && state.slow_ms > 0
          && !state.applying_move.get()
        {
          // SAFETY: `lparam` of `WM_WINDOWPOSCHANGING` points to a
          // writable `WINDOWPOS` that lives for the duration of
          // this call.
          let position = &mut *(lparam.0 as *mut WINDOWPOS);
          let mut current = RECT::default();
          let _ = GetWindowRect(window, &raw mut current);

          let wants_move = position.flags.0 & SWP_NOMOVE.0 == 0
            && (position.x != current.left || position.y != current.top);

          if wants_move {
            state.pending_move.set(Some((position.x, position.y)));
            position.x = current.left;
            position.y = current.top;
            position.flags |= SWP_NOMOVE;

            if SetTimer(window, SLOW_TIMER_ID, state.slow_ms, None) == 0 {
              // Never drop a move silently when the timer cannot be set.
              let pending = state.pending_move.take();
              if let Some((x, y)) = pending {
                apply_move(window, state, x, y);
              }
            }
            return LRESULT(0);
          }
        }
      }
      DefWindowProcW(window, message, wparam, lparam)
    }
    WM_FIXTURE_MOVE => {
      if let Some(state) = fixture_state(window) {
        request_move(window, state, wparam.0 as i32, lparam.0 as i32);
      }
      LRESULT(0)
    }
    WM_FIXTURE_ARM_SLOW => {
      if let Some(state) = fixture_state(window) {
        state.armed.set(true);
      }
      LRESULT(0)
    }
    WM_FIXTURE_HIDE => {
      let _ = ShowWindow(window, SW_HIDE);
      LRESULT(0)
    }
    WM_FIXTURE_SHOW => {
      let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
      let _ = UpdateWindow(window);
      LRESULT(0)
    }
    WM_FIXTURE_QUIT => {
      let _ = DestroyWindow(window);
      // The fixture owner waits in a `GetMessageW` loop; a quit message
      // ends it so the remaining fixtures are destroyed from `main`.
      PostQuitMessage(0);
      LRESULT(0)
    }
    WM_NCDESTROY => {
      let _ = KillTimer(window, PHASE_TIMER_ID);
      let _ = KillTimer(window, SLOW_TIMER_ID);
      let state =
        GetWindowLongPtrW(window, GWLP_USERDATA) as *mut FixtureState;
      if !state.is_null() {
        SetWindowLongPtrW(window, GWLP_USERDATA, 0);
        drop(Box::from_raw(state));
      }
      DefWindowProcW(window, message, wparam, lparam)
    }
    WM_DESTROY => LRESULT(0),
    _ => DefWindowProcW(window, message, wparam, lparam),
  }
}

/// Applies a move immediately.
fn apply_move(window: HWND, state: &FixtureState, x: i32, y: i32) {
  state.applying_move.set(true);
  // SAFETY: The window handle is valid while the state is alive; the
  // `applying_move` guard keeps this move out of the slow-move deferral.
  unsafe {
    let _ = SetWindowPos(
      window,
      HWND::default(),
      x,
      y,
      0,
      0,
      SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
  }
  state.applying_move.set(false);
}

/// Requests a move, deferring it when the fixture is slow.
fn request_move(window: HWND, state: &FixtureState, x: i32, y: i32) {
  if state.slow_ms == 0 {
    apply_move(window, state, x, y);
    return;
  }

  state.pending_move.set(Some((x, y)));

  // SAFETY: The timer belongs to this window and the id is unique to it.
  if unsafe { SetTimer(window, SLOW_TIMER_ID, state.slow_ms, None) } == 0 {
    // Never drop a move silently when the timer cannot be set.
    let pending = state.pending_move.take();
    if let Some((x, y)) = pending {
      apply_move(window, state, x, y);
    }
  }
}

/// Paints the fixture scene into `hdc`.
///
/// # Safety
///
/// `hdc` must be a valid device context usable for drawing.
pub unsafe fn paint_fixture(
  hdc: HDC,
  width: i32,
  height: i32,
  workspace: u32,
  index: u32,
  phase: u32,
) {
  paint_checkerboard(hdc, width, height);

  // Frame.
  for side in [
    RECT {
      left: 0,
      top: 0,
      right: width,
      bottom: 3,
    },
    RECT {
      left: 0,
      top: height - 3,
      right: width,
      bottom: height,
    },
    RECT {
      left: 0,
      top: 0,
      right: 3,
      bottom: height,
    },
    RECT {
      left: width - 3,
      top: 0,
      right: width,
      bottom: height,
    },
  ] {
    fill_rgb(hdc, side, FRAME_RGB);
  }

  let margin = 12;

  // Header with the workspace ID.
  let header = RECT {
    left: margin,
    top: margin,
    right: width - margin,
    bottom: margin + 44,
  };
  fill_rgb(hdc, header, HEADER_RGB);
  draw_text(
    hdc,
    &format!("WS {workspace}  win {index}"),
    margin + 8,
    margin + 10,
    24,
    700,
  );

  // Static color patch and phase marker in the top-right corner.
  let patch = RECT {
    left: width - margin - 64,
    top: header.bottom + 8,
    right: width - margin,
    bottom: header.bottom + 72,
  };
  fill_rgb(hdc, patch, PATCH_RGB);

  let marker = RECT {
    left: width - margin - 64,
    top: patch.bottom + 8,
    right: width - margin,
    bottom: patch.bottom + 56,
  };
  fill_rgb(hdc, marker, phase_rgb(phase));

  // Fine monospace text.
  draw_text(
    hdc,
    &format!("phase {phase:04} abcdefghijklmnopqrstuvwxyz 0123456789"),
    margin,
    height / 2,
    14,
    400,
  );

  // Crisp 1 px edges: white block with single-pixel black columns.
  let edges = RECT {
    left: margin,
    top: height / 2 + 24,
    right: margin + 32,
    bottom: height / 2 + 56,
  };
  fill_rgb(hdc, edges, (255, 255, 255));
  let mut x = edges.left;
  while x < edges.right {
    fill_rgb(
      hdc,
      RECT {
        left: x,
        top: edges.top,
        right: x + 1,
        bottom: edges.bottom,
      },
      (0, 0, 0),
    );
    x += 2;
  }

  // Obstruction patch near the window edge. It overlaps the monitor edge
  // when the fixture is placed against it, which makes clipped pixels
  // obvious.
  let obstruction = RECT {
    left: width - 32,
    top: height / 3,
    right: width,
    bottom: height * 2 / 3,
  };
  fill_rgb(hdc, obstruction, OBSTRUCTION_RGB);
  draw_text(hdc, "EDGE", width - 32, height / 3 - 18, 14, 700);

  // Phase marker in the bottom-right corner.
  let corner = RECT {
    left: width - margin - 24,
    top: height - margin - 24,
    right: width - margin,
    bottom: height - margin,
  };
  fill_rgb(hdc, corner, phase_rgb(phase + 2));
}

/// Paints a light/dark checkerboard covering the whole window.
unsafe fn paint_checkerboard(hdc: HDC, width: i32, height: i32) {
  let full = RECT {
    left: 0,
    top: 0,
    right: width,
    bottom: height,
  };
  fill_rgb(hdc, full, CHECKER_LIGHT);

  let mut y = 0;
  let mut row = 0;
  while y < height {
    let mut x = 0;
    let mut column = 0;
    while x < width {
      if (row + column) % 2 == 1 {
        fill_rgb(
          hdc,
          RECT {
            left: x,
            top: y,
            right: (x + CHECKER_SIZE).min(width),
            bottom: (y + CHECKER_SIZE).min(height),
          },
          CHECKER_DARK,
        );
      }
      x += CHECKER_SIZE;
      column += 1;
    }
    y += CHECKER_SIZE;
    row += 1;
  }
}

/// Fills a rectangle with an RGB color.
unsafe fn fill_rgb(hdc: HDC, rect: RECT, rgb: (u8, u8, u8)) {
  let brush = CreateSolidBrush(COLORREF(colorref(rgb)));
  if brush.0 == 0 {
    return;
  }
  FillRect(hdc, &rect, brush);
  let _ = DeleteObject(HGDIOBJ(brush.0));
}

/// Draws one line of monospace text.
unsafe fn draw_text(
  hdc: HDC,
  text: &str,
  x: i32,
  y: i32,
  height: i32,
  weight: i32,
) {
  let font = CreateFontW(
    height,
    0,
    0,
    0,
    weight,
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

  let old_font = SelectObject(hdc, HGDIOBJ(font.0));
  let _ = SetBkMode(hdc, TRANSPARENT);
  let _ = SetTextColor(hdc, COLORREF(colorref(TEXT_RGB)));

  let wide: Vec<u16> = text.encode_utf16().collect();
  let _ = TextOutW(hdc, x, y, &wide);

  SelectObject(hdc, old_font);
  let _ = DeleteObject(HGDIOBJ(font.0));
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn class_name_constant_matches_wide_literal() {
    // SAFETY: The `w!` literal is a valid null-terminated static string.
    let wide = unsafe { FIXTURE_CLASS.as_wide() };

    assert_eq!(
      wide,
      FIXTURE_CLASS_NAME.encode_utf16().collect::<Vec<_>>()
    );
  }

  #[test]
  fn fixture_titles_name_workspace_and_index() {
    assert_eq!(fixture_title(2, 3, false), "wa2-fixture-ws2-i3");
    assert_eq!(fixture_title(1, 0, true), "wa2-fixture-ws1-i0-slow");
  }

  #[test]
  fn colorref_packs_rgb_in_windows_order() {
    assert_eq!(colorref((0x12, 0x34, 0x56)), 0x0056_3412);
  }

  #[test]
  fn phase_colors_cycle() {
    assert_eq!(phase_rgb(0), PHASE_RGB[0]);
    assert_eq!(phase_rgb(PHASE_RGB.len() as u32), PHASE_RGB[0]);
    assert_eq!(
      phase_rgb(u32::MAX),
      PHASE_RGB[u32::MAX as usize % PHASE_RGB.len()]
    );
  }

  #[test]
  fn test_area_is_centered_and_clamped() {
    let area = test_area(false).unwrap();
    assert!(area.right > area.left);
    assert!(area.bottom > area.top);

    let full = test_area(true).unwrap();
    assert_eq!(full.left, 0);
    assert_eq!(full.top, 0);
  }
}
