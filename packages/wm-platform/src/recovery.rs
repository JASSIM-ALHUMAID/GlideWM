//! Windows recovery shared by the WM and its out-of-process watcher.
//!
//! Properties belong to the HWND lifetime. A destroyed window does not
//! leave a stale handle in a second process's list. The value identifies
//! the managing process, so an old watcher skips a new WM's windows.

use std::process;

use tracing::warn;
use windows::{
  core::{w, HRESULT, PCWSTR},
  Win32::{
    Foundation::{
      CloseHandle, ERROR_INVALID_PARAMETER, HANDLE, WAIT_OBJECT_0,
    },
    Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST},
    System::Threading::{
      OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
    },
    UI::WindowsAndMessaging::{GetPropW, RemovePropW, SetPropW},
  },
};

use crate::{
  platform_impl, Error, NativeWindow, NativeWindowWindowsExt,
  OpacityValue, Rect, Result,
};

const MANAGED: PCWSTR = w!("GlideWM.Managed");
const CLOAKED: PCWSTR = w!("GlideWM.Cloaked");
const HIDDEN: PCWSTR = w!("GlideWM.Hidden");

/// Checks a process ID stored as opaque integer data, never a pointer.
fn owns(window: &NativeWindow, key: PCWSTR, pid: u32) -> bool {
  // SAFETY: All property names are static, null-terminated strings.
  let value = unsafe { GetPropW(window.hwnd(), key) };
  pid != 0 && u32::try_from(value.0) == Ok(pid)
}

/// Records ownership before changing a window.
fn mark(window: &NativeWindow, key: PCWSTR) -> Result<()> {
  let value = HANDLE(isize::try_from(process::id())?);
  // SAFETY: The key is static and the value carries only the PID.
  unsafe { SetPropW(window.hwnd(), key, value) }?;
  Ok(())
}

/// Removes only the specified owner's property.
fn clear(window: &NativeWindow, key: PCWSTR, pid: u32) {
  if owns(window, key, pid) {
    // SAFETY: The key is static. The returned integer owns no resource.
    let _ = unsafe { RemovePropW(window.hwnd(), key) };
  }
}

/// Registers a window once its initial rules have accepted it.
pub fn track(window: &NativeWindow) -> Result<()> {
  mark(window, MANAGED)
}

/// Whether the current WM has accepted this window.
#[must_use]
pub fn is_tracked(window: &NativeWindow) -> bool {
  owns(window, MANAGED, process::id())
}

/// Forgets a window that closed or hid itself to the tray.
pub fn forget(window: &NativeWindow) {
  for key in [CLOAKED, HIDDEN, MANAGED] {
    clear(window, key, process::id());
  }
}

/// Records the WM's visibility changes, including animation cloaks.
/// A failed reveal keeps the marker for another attempt at shutdown.
fn set_hidden_state(
  window: &NativeWindow,
  key: PCWSTR,
  hidden: bool,
  apply: impl FnOnce() -> Result<()>,
) -> Result<()> {
  let pid = process::id();
  let was_owned = owns(window, key, pid);
  if !hidden && !was_owned {
    return Ok(());
  }
  if hidden && !was_owned {
    mark(window, key)?;
  }

  let result = apply();
  if (result.is_ok() && !hidden) || (result.is_err() && !was_owned) {
    clear(window, key, pid);
  }
  result
}

/// Applies a WM-owned cloak, including temporary animation cloaks.
pub fn set_cloaked(window: &NativeWindow, cloaked: bool) -> Result<()> {
  set_hidden_state(window, CLOAKED, cloaked, || {
    window.set_cloaked(cloaked)
  })
}

/// Applies the ordinary hide method.
pub fn set_hidden(window: &NativeWindow, hidden: bool) -> Result<()> {
  set_hidden_state(window, HIDDEN, hidden, || {
    if hidden {
      window.hide()
    } else {
      window.show()
    }
  })
}

/// Returns a reachable frame only if the title bar is off-screen or
/// reduced to a sliver. Keep usable placements exactly as they are.
fn reachable_frame(frame: &Rect, area: &Rect) -> Option<Rect> {
  let width = frame.width().min(area.width());
  let height = frame.height().min(area.height());
  if width <= 0 || height <= 0 {
    return None;
  }

  let title = Rect::from_xy(
    frame.left,
    frame.top,
    frame.width(),
    frame.height().min(40),
  );
  if title.x_overlap(area) >= width.min(64)
    && title.y_overlap(area) >= height.min(16)
  {
    return None;
  }

  Some(Rect::from_xy(
    frame.left.clamp(area.left, area.right - width),
    frame.top.clamp(area.top, area.bottom - height),
    width,
    height,
  ))
}

/// Uses the live monitor topology even when a dock was disconnected.
fn recover_position(window: &NativeWindow) -> Result<()> {
  if window.is_minimized()? || window.is_maximized()? {
    return Ok(());
  }

  // SAFETY: The call only reads the HWND. An invalid monitor will
  // fail the subsequent working-area query.
  let monitor = unsafe {
    MonitorFromWindow(window.hwnd(), MONITOR_DEFAULTTONEAREST)
  };
  let area = platform_impl::Display::new(monitor.0).working_area()?;
  let frame = window.frame_with_shadows()?;
  if let Some(target) = reachable_frame(&frame, &area) {
    window.set_frame(&target)?;
  }
  Ok(())
}

/// Releases only visibility changes registered by this WM.
pub fn reveal(window: &NativeWindow, pid: u32) {
  if owns(window, CLOAKED, pid) {
    if let Err(err) = window.set_cloaked(false) {
      warn!("Failed to remove WM cloak: {err}");
    } else {
      clear(window, CLOAKED, pid);
    }
  }

  if owns(window, HIDDEN, pid) {
    if let Err(err) = window.show() {
      warn!("Failed to show hidden window: {err}");
    } else {
      clear(window, HIDDEN, pid);
    }
  }
}

/// Restores a window on normal shutdown, ignore or watcher recovery.
/// Visibility is recovered independently of any positioning error.
pub fn restore(window: &NativeWindow, pid: u32) {
  if !owns(window, MANAGED, pid) {
    return;
  }

  if let Err(err) = recover_position(window) {
    warn!("Failed to restore window position: {err}");
  }

  reveal(window, pid);

  let _ = window.set_taskbar_visibility(true);
  let _ = window.set_border_color(None);
  let _ = window.set_transparency(&OpacityValue::from_alpha(u8::MAX));

  // Leave failed reveals registered for the watcher's final pass.
  if !owns(window, CLOAKED, pid) && !owns(window, HIDDEN, pid) {
    clear(window, MANAGED, pid);
  }
}

/// Blocks on the WM process, then recovers any remaining owned windows.
/// Normal shutdown already removed their markers. No IPC subscription
/// or periodically refreshed handle list is needed.
pub fn watch_process(pid: u32) -> Result<()> {
  if pid == 0 || pid == process::id() {
    return Err(Error::Platform("Invalid WM process ID.".into()));
  }

  // SAFETY: Request only the right to wait for this process. The handle
  // is valid through the synchronous wait and closed exactly once.
  match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
    Ok(handle) => {
      // SAFETY: This is a live process handle owned by this function.
      let status = unsafe { WaitForSingleObject(handle, INFINITE) };
      // SAFETY: The handle is no longer being waited on.
      let _ = unsafe { CloseHandle(handle) };
      if status != WAIT_OBJECT_0 {
        return Err(Error::Platform("Failed to wait for the WM.".into()));
      }
    }
    // The WM may have exited before the watcher was scheduled.
    Err(err)
      if err.code() == HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) => {}

    Err(err) => return Err(err.into()),
  }

  for window in platform_impl::top_level_windows()? {
    restore(&window, pid);
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn recovers_parked_windows_on_every_edge() {
    let area = Rect::from_xy(-1600, 20, 1600, 900);
    for (x, y) in [(-2200, 50), (64, 50), (-800, -500), (-800, 919)] {
      let frame = Rect::from_xy(x, y, 500, 400);
      let target = reachable_frame(&frame, &area).unwrap();
      assert_eq!(target.intersection_area(&area), 500 * 400);
      assert_eq!(reachable_frame(&target, &area), None);
    }
  }

  #[test]
  fn preserves_usable_frames_and_handles_small_displays() {
    let area = Rect::from_xy(0, 0, 800, 600);
    let visible = Rect::from_xy(-50, -8, 500, 400);
    assert_eq!(reachable_frame(&visible, &area), None);
    let large = Rect::from_xy(3000, 0, 1920, 1080);
    assert_eq!(reachable_frame(&large, &area), Some(area));
    assert_eq!(reachable_frame(&large, &Rect::from_xy(0, 0, 0, 0)), None);
  }
}
