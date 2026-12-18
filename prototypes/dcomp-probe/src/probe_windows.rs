//! Probe-owned windows: checkerboard backdrop, DirectComposition overlay
//! and the same-process layered child fixture.

use std::{
  cell::Cell,
  sync::atomic::{AtomicBool, Ordering},
  thread,
  time::{Duration, Instant},
};

use dcomp_probe::{
  paint_scene, CHILD_CLASS, CHECKER_DARK, CHECKER_LIGHT, CHECKER_SIZE,
  MARKER_INTERVAL_MS, SOURCE_TIMER_ID,
};
use windows::{
  core::PCWSTR,
  Win32::{
    Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{
      BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, GetDC,
      HDC, HGDIOBJ, InvalidateRect, PAINTSTRUCT, ReleaseDC, UpdateWindow,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DispatchMessageW,
      GetClientRect, GetWindowLongPtrW, KillTimer, PeekMessageW,
      RegisterClassW,
      SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos,
      ShowWindow, TranslateMessage, GWLP_USERDATA,
      HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA, MSG, PM_REMOVE, SWP_NOACTIVATE,
      SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, WM_APP,
      WM_DESTROY, WM_ERASEBKGND, WM_NCCREATE, WM_NCDESTROY, WM_NCHITTEST,
      WM_PAINT, WM_TIMER, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_EX_LAYERED,
      WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
      WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
    },
  },
};

use dcomp_probe::{BACKDROP_CLASS, OVERLAY_CLASS};

/// Message used to show or hide the child fixture (`wparam != 0` hides).
pub const WM_CHILD_HIDE: u32 = WM_APP + 20;

static BACKDROP_REGISTERED: AtomicBool = AtomicBool::new(false);
static OVERLAY_REGISTERED: AtomicBool = AtomicBool::new(false);
static CHILD_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Creates the checkerboard backdrop window.
pub fn create_backdrop(rect: RECT) -> Result<HWND, String> {
  register_backdrop()?;

  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| format!("GetModuleHandleW: {err}"))?;
    let window = CreateWindowExW(
      WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
      BACKDROP_CLASS,
      PCWSTR::null(),
      WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN,
      rect.left,
      rect.top,
      rect.right - rect.left,
      rect.bottom - rect.top,
      None,
      None,
      instance,
      None,
    );

    if window.0 == 0 {
      let error = windows::core::Error::from_win32();
      return Err(format!("CreateWindowExW(backdrop) failed: {error}"));
    }

    let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
    Ok(window)
  }
}

/// Creates a topmost, fully transparent overlay window.
pub fn create_overlay(rect: RECT) -> Result<HWND, String> {
  register_overlay()?;

  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| format!("GetModuleHandleW: {err}"))?;
    let window = CreateWindowExW(
      WS_EX_NOREDIRECTIONBITMAP
        | WS_EX_TOPMOST
        | WS_EX_TRANSPARENT
        | WS_EX_TOOLWINDOW
        | WS_EX_NOACTIVATE,
      OVERLAY_CLASS,
      PCWSTR::null(),
      WS_POPUP | WS_VISIBLE,
      rect.left,
      rect.top,
      rect.right - rect.left,
      rect.bottom - rect.top,
      None,
      None,
      instance,
      None,
    );

    if window.0 == 0 {
      let error = windows::core::Error::from_win32();
      return Err(format!("CreateWindowExW(overlay) failed: {error}"));
    }

    let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
    Ok(window)
  }
}

/// Creates a layered child of `parent` with the fixture scene.
pub fn create_layered_child(
  parent: HWND,
  rect: RECT,
) -> Result<HWND, String> {
  register_child()?;

  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| format!("GetModuleHandleW: {err}"))?;

    // Some desktop configurations reject `WS_EX_NOACTIVATE` on a layered
    // child window, so fall back to the minimal layered style.
    let mut window = HWND::default();
    let mut last_error = windows::core::Error::from_win32();
    for style in [WS_EX_LAYERED | WS_EX_NOACTIVATE, WS_EX_LAYERED] {
      window = CreateWindowExW(
        style,
        CHILD_CLASS,
        PCWSTR::null(),
        WS_CHILD | WS_VISIBLE,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        parent,
        None,
        instance,
        None,
      );
      if window.0 != 0 {
        break;
      }
      last_error = windows::core::Error::from_win32();
    }

    if window.0 == 0 {
      return Err(format!("CreateWindowExW(child) failed: {last_error}"));
    }

    initialize_layered(window, rect);
    Ok(window)
  }
}

/// Creates a layered top-level window owned by `owner` with the fixture
/// scene.
pub fn create_layered_toplevel(
  owner: HWND,
  rect: RECT,
) -> Result<HWND, String> {
  register_child()?;

  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| format!("GetModuleHandleW: {err}"))?;
    let window = CreateWindowExW(
      WS_EX_LAYERED | WS_EX_NOACTIVATE,
      CHILD_CLASS,
      PCWSTR::null(),
      WS_POPUP | WS_VISIBLE,
      rect.left,
      rect.top,
      rect.right - rect.left,
      rect.bottom - rect.top,
      owner,
      None,
      instance,
      None,
    );

    if window.0 == 0 {
      let error = windows::core::Error::from_win32();
      return Err(format!("CreateWindowExW(toplevel) failed: {error}"));
    }

    initialize_layered(window, rect);
    Ok(window)
  }
}

/// Registers the fixture state and starts its marker timer.
unsafe fn initialize_layered(window: HWND, rect: RECT) {
  let state = Box::new(ChildState {
    width: rect.right - rect.left,
    height: rect.bottom - rect.top,
    phase: Cell::new(0),
  });
  SetWindowLongPtrW(window, GWLP_USERDATA, Box::into_raw(state) as isize);

  let _ = SetLayeredWindowAttributes(window, COLORREF(0), 178, LWA_ALPHA);
  let _ = SetTimer(window, SOURCE_TIMER_ID, MARKER_INTERVAL_MS, None);
  let _ = UpdateWindow(window);
}

/// Shows or hides a window.
pub fn set_visible(window: HWND, visible: bool) {
  // SAFETY: The API validates the handle.
  unsafe {
    let _ = ShowWindow(window, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
  }
}

/// Keeps an overlay above every other window.
pub fn raise_overlay(window: HWND) {
  // SAFETY: The API validates the handle.
  unsafe {
    let _ = SetWindowPos(
      window,
      HWND_TOPMOST,
      0,
      0,
      0,
      0,
      SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
  }
}

/// Pumps all pending window messages without waiting.
pub fn pump_messages() {
  let mut message = MSG::default();

  // SAFETY: `message` is a valid writable `MSG`.
  unsafe {
    while PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE).as_bool() {
      let _ = TranslateMessage(&raw const message);
      DispatchMessageW(&raw const message);
    }
  }
}

/// Pumps window messages for the given duration.
pub fn pump_for(duration: Duration) {
  let deadline = Instant::now() + duration;

  while Instant::now() < deadline {
    pump_messages();
    thread::sleep(Duration::from_millis(4));
  }
}

/// Registers the backdrop window class.
fn register_backdrop() -> Result<(), String> {
  if BACKDROP_REGISTERED.load(Ordering::Acquire) {
    return Ok(());
  }

  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| format!("GetModuleHandleW: {err}"))?;
    let class = WNDCLASSW {
      lpszClassName: BACKDROP_CLASS,
      lpfnWndProc: Some(backdrop_proc),
      hInstance: instance.into(),
      ..Default::default()
    };
    if RegisterClassW(&raw const class) == 0 {
      return Err("RegisterClassW(backdrop) failed".to_string());
    }
  }

  BACKDROP_REGISTERED.store(true, Ordering::Release);
  Ok(())
}

/// Registers the overlay window class.
fn register_overlay() -> Result<(), String> {
  if OVERLAY_REGISTERED.load(Ordering::Acquire) {
    return Ok(());
  }

  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| format!("GetModuleHandleW: {err}"))?;
    let class = WNDCLASSW {
      lpszClassName: OVERLAY_CLASS,
      lpfnWndProc: Some(overlay_proc),
      hInstance: instance.into(),
      ..Default::default()
    };
    if RegisterClassW(&raw const class) == 0 {
      return Err("RegisterClassW(overlay) failed".to_string());
    }
  }

  OVERLAY_REGISTERED.store(true, Ordering::Release);
  Ok(())
}

/// Registers the child fixture class.
fn register_child() -> Result<(), String> {
  if CHILD_REGISTERED.load(Ordering::Acquire) {
    return Ok(());
  }

  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| format!("GetModuleHandleW: {err}"))?;
    let class = WNDCLASSW {
      lpszClassName: CHILD_CLASS,
      lpfnWndProc: Some(child_proc),
      hInstance: instance.into(),
      ..Default::default()
    };
    if RegisterClassW(&raw const class) == 0 {
      return Err("RegisterClassW(child) failed".to_string());
    }
  }

  CHILD_REGISTERED.store(true, Ordering::Release);
  Ok(())
}

/// Window procedure of the checkerboard backdrop.
unsafe extern "system" fn backdrop_proc(
  window: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match message {
    WM_PAINT => {
      let mut paint = PAINTSTRUCT::default();
      let hdc = BeginPaint(window, &raw mut paint);
      paint_checkerboard(hdc, window);
      let _ = EndPaint(window, &raw const paint);
      LRESULT(0)
    }
    WM_ERASEBKGND => LRESULT(1),
    WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
    _ => DefWindowProcW(window, message, wparam, lparam),
  }
}

/// Paints the checkerboard into the backdrop.
unsafe fn paint_checkerboard(hdc: HDC, window: HWND) {
  let mut rect = RECT::default();
  let _ = GetClientRect(window, &raw mut rect);

  let light = CreateSolidBrush(COLORREF(dcomp_probe::colorref(CHECKER_LIGHT)));
  FillRect(hdc, &rect, light);
  let _ = DeleteObject(HGDIOBJ(light.0));

  let dark = CreateSolidBrush(COLORREF(dcomp_probe::colorref(CHECKER_DARK)));
  let mut y = 0;
  let mut row = 0;
  while y < rect.bottom {
    let mut x = 0;
    let mut column = 0;
    while x < rect.right {
      if (row + column) % 2 == 1 {
        let square = RECT {
          left: x,
          top: y,
          right: (x + CHECKER_SIZE).min(rect.right),
          bottom: (y + CHECKER_SIZE).min(rect.bottom),
        };
        FillRect(hdc, &square, dark);
      }
      x += CHECKER_SIZE;
      column += 1;
    }
    y += CHECKER_SIZE;
    row += 1;
  }
  let _ = DeleteObject(HGDIOBJ(dark.0));
}

/// Window procedure of the transparent overlay.
unsafe extern "system" fn overlay_proc(
  window: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match message {
    WM_PAINT => {
      // Validate the update region even though the window paints nothing;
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

/// State of the same-process child fixture.
struct ChildState {
  width: i32,
  height: i32,
  phase: Cell<u32>,
}

/// Returns the child fixture state owned by the window.
///
/// # Safety
///
/// Requires the user data slot to hold a pointer created by
/// [`create_layered_child`].
unsafe fn child_state(window: HWND) -> Option<&'static ChildState> {
  let pointer = GetWindowLongPtrW(window, GWLP_USERDATA) as *const ChildState;
  pointer.as_ref()
}

/// Window procedure of the child fixture.
unsafe extern "system" fn child_proc(
  window: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match message {
    WM_NCCREATE => LRESULT(1),
    WM_PAINT => {
      let mut paint = PAINTSTRUCT::default();
      let _ = BeginPaint(window, &raw mut paint);
      if let Some(state) = child_state(window) {
        let hdc = GetDC(window);
        paint_scene(hdc, state.width, state.height, state.phase.get());
        ReleaseDC(window, hdc);
      }
      let _ = EndPaint(window, &raw const paint);
      LRESULT(0)
    }
    WM_TIMER => {
      if let Some(state) = child_state(window) {
        state.phase.set(state.phase.get().wrapping_add(1));
      }
      let _ = InvalidateRect(window, None, BOOL::from(false));
      let _ = UpdateWindow(window);
      LRESULT(0)
    }
    WM_CHILD_HIDE => {
      let _ = ShowWindow(window, if wparam.0 == 0 { SW_SHOWNOACTIVATE } else { SW_HIDE });
      LRESULT(0)
    }
    WM_NCDESTROY => {
      let _ = KillTimer(window, SOURCE_TIMER_ID);
      let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut ChildState;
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
