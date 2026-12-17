use std::{
  sync::{Arc, Mutex, MutexGuard, PoisonError},
  time::{Duration, Instant},
};

use tokio::task;
use tracing::warn;
use windows::{
  core::{w, PCWSTR, PWSTR},
  Win32::{
    Foundation::{CloseHandle, BOOL, HWND, LPARAM, POINT, RECT, WPARAM},
    Graphics::Dwm::{
      DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_BORDER_COLOR,
      DWMWA_CLOAKED, DWMWA_COLOR_NONE, DWMWA_EXTENDED_FRAME_BOUNDS,
      DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DEFAULT, DWMWCP_DONOTROUND,
      DWMWCP_ROUND, DWMWCP_ROUNDSMALL, DWM_CLOAKED_APP,
    },
    System::{
      SystemInformation::GetTickCount,
      Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
      },
    },
    UI::{
      Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEINPUT,
      },
      WindowsAndMessaging::{
        EnumWindows, GetAncestor, GetClassNameW, GetDesktopWindow,
        GetForegroundWindow, GetLayeredWindowAttributes, GetPropW,
        GetShellWindow, GetWindow, GetWindowLongPtrW, GetWindowRect,
        GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow,
        IsIconic, IsWindow, IsWindowVisible, IsZoomed, PostMessageW,
        SendNotifyMessageW, SetForegroundWindow,
        SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPlacement,
        SetWindowPos, ShowWindowAsync, WindowFromPoint, GA_ROOT,
        GWL_EXSTYLE, GWL_STYLE, GW_OWNER, HWND_NOTOPMOST, HWND_TOP,
        HWND_TOPMOST, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA,
        LWA_COLORKEY, SC_MINIMIZE, SET_WINDOW_POS_FLAGS,
        SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOCOPYBITS, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSENDCHANGING,
        SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_MAXIMIZE,
        SW_MINIMIZE, SW_RESTORE, SW_SHOWNA, WINDOWPLACEMENT,
        WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_SYSCOMMAND,
        WPF_ASYNCWINDOWPLACEMENT, WS_DLGFRAME, WS_EX_LAYERED,
        WS_THICKFRAME,
      },
    },
  },
};

use super::com::{IApplicationView, COM_INIT};
use crate::{
  Color, CornerStyle, Delta, Dispatcher, LengthValue, OpacityValue, Point,
  Rect, RectDelta, WindowId, WindowZOrder,
};

/// Window property that external animation tools (e.g. the Windhawk
/// "Hyprland Animations" mod) set while they cloak a window to animate it.
/// Its value is the `GetTickCount` time at which the window was cloaked.
const EXTERNAL_ANIMATION_PROP: PCWSTR = w!("WindhawkAnimations.Concealed");

/// Age after which an external animation marker is considered stale (e.g.
/// left behind by a tool that crashed mid-animation).
const EXTERNAL_ANIMATION_MAX_AGE_MS: u32 = 10_000;

/// Magic number used to identify programmatic mouse inputs from our own
/// process.
pub(crate) const FOREGROUND_INPUT_IDENTIFIER: u32 = 6379;

/// How long a requested minimize is given to take effect before it's
/// forced.
const MINIMIZE_GRACE: Duration = Duration::from_millis(500);

/// What [`MinimizeTracker::next_action`] decides a minimize request does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MinimizeAction {
  /// Request the minimize the way the minimize button does.
  Post,

  /// Minimize directly through the system, because the request that was
  /// posted earlier didn't take effect in time.
  Force,

  /// A request is still pending; do nothing.
  Wait,
}

/// Tracks the minimize that was requested for a window.
///
/// Posting `SC_MINIMIZE` only queues the request on the window's thread,
/// so the window isn't minimized yet when the call returns. Callers that
/// re-apply a window's state on every redraw would post the request again
/// each time. The tracker makes repeated requests no-ops while the posted
/// one is pending, and escalates to a direct minimize if it doesn't take
/// effect within [`MINIMIZE_GRACE`] (e.g. the app swallows the command).
#[derive(Debug, Default)]
struct MinimizeTracker {
  /// When the latest request was made, if one is pending.
  requested_at: Option<std::time::Instant>,
}

impl MinimizeTracker {
  /// Decides what a minimize request at `now` does, and records it.
  fn next_action(&mut self, now: std::time::Instant) -> MinimizeAction {
    match self.requested_at {
      None => {
        self.requested_at = Some(now);
        MinimizeAction::Post
      }
      Some(requested_at)
        if now.saturating_duration_since(requested_at)
          >= MINIMIZE_GRACE =>
      {
        self.requested_at = Some(now);
        MinimizeAction::Force
      }
      Some(_) => MinimizeAction::Wait,
    }
  }

  /// Forgets the pending request, e.g. because the window is minimized
  /// or the request failed.
  fn clear(&mut self) {
    self.requested_at = None;
  }
}

/// Platform-specific implementation of [`NativeWindow`].
#[derive(Clone, Debug)]
pub(crate) struct NativeWindow {
  pub(crate) handle: isize,

  /// Pending minimize of the window. Shared between clones, which all
  /// refer to the same window.
  pending_minimize: Arc<Mutex<MinimizeTracker>>,
}

impl NativeWindow {
  /// Creates an instance of `NativeWindow`.
  #[must_use]
  pub(crate) fn new(handle: isize) -> Self {
    Self {
      handle,
      pending_minimize: Arc::default(),
    }
  }

  /// Locks the pending minimize of the window.
  fn minimize_tracker(&self) -> MutexGuard<'_, MinimizeTracker> {
    // The tracker holds plain data, so it's valid even if a holder
    // panicked.
    self
      .pending_minimize
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
  }

  /// Implements [`NativeWindow::id`].
  #[must_use]
  pub(crate) fn id(&self) -> WindowId {
    WindowId(self.handle)
  }

  /// Implements [`NativeWindow::title`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn title(&self) -> crate::Result<String> {
    let mut text: [u16; 512] = [0; 512];
    // SAFETY: `GetWindowTextW` writes at most `text.len()` UTF-16 units
    // into the stack buffer `text`, which outlives the call; an invalid
    // handle yields a zero length.
    let length = unsafe { GetWindowTextW(self.hwnd(), &mut text) };

    #[allow(clippy::cast_sign_loss)]
    Ok(String::from_utf16_lossy(&text[..length as usize]))
  }

  /// Implements [`NativeWindow::process_name`].
  pub(crate) fn process_name(&self) -> crate::Result<String> {
    let mut process_id = 0u32;
    // SAFETY: `process_id` is a live local, so the out-pointer is valid
    // for the write.
    unsafe {
      GetWindowThreadProcessId(self.hwnd(), Some(&raw mut process_id));
    }

    // SAFETY: `OpenProcess` takes plain values only; failure is returned
    // as an error and propagated.
    let process_handle = unsafe {
      OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)
    }?;

    let mut buffer = [0u16; 256];
    let mut length = u32::try_from(buffer.len())?;

    // SAFETY: `buffer` and `length` are live locals and `length` holds
    // the buffer's capacity in UTF-16 units, so the write stays in
    // bounds. `process_handle` was opened above and is closed exactly
    // once.
    unsafe {
      let query_res = QueryFullProcessImageNameW(
        process_handle,
        PROCESS_NAME_WIN32,
        PWSTR(buffer.as_mut_ptr()),
        &raw mut length,
      );

      // Always close the process handle regardless of the query result.
      CloseHandle(process_handle)?;

      query_res
    }?;

    let exe_path = String::from_utf16_lossy(&buffer[..length as usize]);

    exe_path
      .split('\\')
      .next_back()
      .map(|file_name| {
        file_name.split('.').next().unwrap_or(file_name).to_string()
      })
      .ok_or_else(|| {
        crate::Error::Platform("Failed to parse process name.".to_string())
      })
  }

  /// Implements [`NativeWindow::frame`].
  pub(crate) fn frame(&self) -> crate::Result<Rect> {
    let mut rect = RECT::default();

    // SAFETY: `rect` is a live `RECT` and the size passed matches it, as
    // `DWMWA_EXTENDED_FRAME_BOUNDS` requires.
    let dwm_res = unsafe {
      #[allow(clippy::cast_possible_truncation)]
      DwmGetWindowAttribute(
        self.hwnd(),
        DWMWA_EXTENDED_FRAME_BOUNDS,
        std::ptr::from_mut(&mut rect).cast(),
        std::mem::size_of::<RECT>() as u32,
      )
    };

    if let Ok(()) = dwm_res {
      Ok(Rect::from_ltrb(
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
      ))
    } else {
      warn!("Failed to get window's frame position. Falling back to border position.");
      self.frame_with_shadows()
    }
  }

  /// Implements [`NativeWindow::position`].
  pub(crate) fn position(&self) -> crate::Result<(f64, f64)> {
    let frame = self.frame()?;
    Ok((f64::from(frame.left), f64::from(frame.top)))
  }

  /// Implements [`NativeWindow::size`].
  pub(crate) fn size(&self) -> crate::Result<(f64, f64)> {
    let frame = self.frame()?;
    Ok((f64::from(frame.width()), f64::from(frame.height())))
  }

  /// Implements [`NativeWindow::is_valid`].
  pub(crate) fn is_valid(&self) -> bool {
    // SAFETY: `IsWindow` only reads the window table; an invalid handle
    // returns `false`.
    unsafe { IsWindow(self.hwnd()) }.as_bool()
  }

  /// Implements [`NativeWindowWindowsExt::has_visible_style`].
  pub(crate) fn has_visible_style(&self) -> bool {
    // SAFETY: `IsWindowVisible` only reads the window's state; an invalid
    // handle returns `false`.
    unsafe { IsWindowVisible(self.hwnd()) }.as_bool()
  }

  /// Implements
  /// [`NativeWindowWindowsExt::is_cloaked_by_external_animation`].
  pub(crate) fn is_cloaked_by_external_animation(&self) -> bool {
    // SAFETY: `GetPropW` only reads the window's property list, and
    // returns a null handle for windows that no longer exist.
    let marker = unsafe { GetPropW(self.hwnd(), EXTERNAL_ANIMATION_PROP) };

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let cloaked_at = marker.0 as u32;
    if cloaked_at == 0 {
      return false;
    }

    // SAFETY: `GetTickCount` has no preconditions.
    let age_ms = unsafe { GetTickCount() }.wrapping_sub(cloaked_at);

    age_ms < EXTERNAL_ANIMATION_MAX_AGE_MS
      && self.has_visible_style()
      && self
        .cloak_flags()
        .is_ok_and(|flags| flags & DWM_CLOAKED_APP != 0)
  }

  /// Implements [`NativeWindow::is_visible`].
  pub(crate) fn is_visible(&self) -> crate::Result<bool> {
    // SAFETY: `IsWindowVisible` only reads the window's state; an invalid
    // handle returns `false`.
    let is_visible = unsafe { IsWindowVisible(self.hwnd()) }.as_bool();

    Ok(is_visible && !self.is_cloaked()?)
  }

  /// Implements [`NativeWindow::is_minimized`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn is_minimized(&self) -> crate::Result<bool> {
    // SAFETY: `IsIconic` only reads the window's state; an invalid handle
    // returns `false`.
    let is_minimized = unsafe { IsIconic(self.hwnd()) }.as_bool();

    if is_minimized {
      self.minimize_tracker().clear();
    }

    Ok(is_minimized)
  }

  /// Implements [`NativeWindow::is_maximized`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn is_maximized(&self) -> crate::Result<bool> {
    // SAFETY: `IsZoomed` only reads the window's state; an invalid handle
    // returns `false`.
    Ok(unsafe { IsZoomed(self.hwnd()) }.as_bool())
  }

  /// Implements [`NativeWindow::is_resizable`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn is_resizable(&self) -> crate::Result<bool> {
    Ok(self.has_window_style(WS_THICKFRAME))
  }

  /// Implements [`NativeWindow::is_desktop_window`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn is_desktop_window(&self) -> crate::Result<bool> {
    Ok(*self == desktop_window())
  }

  /// Implements [`NativeWindow::set_frame`].
  pub(crate) fn set_frame(&self, rect: &Rect) -> crate::Result<()> {
    // SAFETY: `SetWindowPos` takes plain values only and has no
    // memory-safety requirements; an invalid handle makes the call fail.
    unsafe {
      SetWindowPos(
        self.hwnd(),
        HWND_NOTOPMOST,
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
        SWP_NOACTIVATE
          | SWP_NOZORDER
          | SWP_NOCOPYBITS
          | SWP_NOSENDCHANGING
          | SWP_ASYNCWINDOWPOS
          | SWP_FRAMECHANGED,
      )
    }?;

    Ok(())
  }

  /// Implements [`NativeWindow::resize`].
  pub(crate) fn resize(
    &self,
    width: i32,
    height: i32,
  ) -> crate::Result<()> {
    // SAFETY: `SetWindowPos` takes plain values only and has no
    // memory-safety requirements; an invalid handle makes the call fail.
    unsafe {
      SetWindowPos(
        self.hwnd(),
        HWND_NOTOPMOST,
        0,
        0,
        width,
        height,
        SWP_NOACTIVATE
          | SWP_NOZORDER
          | SWP_NOMOVE
          | SWP_NOCOPYBITS
          | SWP_NOSENDCHANGING
          | SWP_ASYNCWINDOWPOS
          | SWP_FRAMECHANGED,
      )
    }?;

    Ok(())
  }

  /// Implements [`NativeWindow::reposition`].
  pub(crate) fn reposition(&self, x: i32, y: i32) -> crate::Result<()> {
    // SAFETY: `SetWindowPos` takes plain values only and has no
    // memory-safety requirements; an invalid handle makes the call fail.
    unsafe {
      SetWindowPos(
        self.hwnd(),
        HWND_NOTOPMOST,
        x,
        y,
        0,
        0,
        SWP_NOACTIVATE
          | SWP_NOZORDER
          | SWP_NOSIZE
          | SWP_NOCOPYBITS
          | SWP_NOSENDCHANGING
          | SWP_ASYNCWINDOWPOS
          | SWP_FRAMECHANGED,
      )
    }?;

    Ok(())
  }

  /// Implements [`NativeWindow::minimize`].
  pub(crate) fn minimize(&self) -> crate::Result<()> {
    let action = self.minimize_tracker().next_action(Instant::now());

    let result = match action {
      MinimizeAction::Wait => return Ok(()),
      MinimizeAction::Post => self.post_minimize(),
      MinimizeAction::Force => self.force_minimize(),
    };

    // A failed request isn't pending, so the next call tries again.
    if result.is_err() {
      self.minimize_tracker().clear();
    }

    result
  }

  /// Requests the minimize the way the window's minimize button does, so
  /// that the app (and tools hooked into it, such as minimize animations)
  /// handle it like a minimize by the user.
  ///
  /// Falls back to [`Self::force_minimize`] for windows that can't be
  /// posted to.
  fn post_minimize(&self) -> crate::Result<()> {
    // A hung window never processes the posted message, whereas
    // `ShowWindowAsync` is carried out by the system.
    // SAFETY: `IsHungAppWindow` only reads the window's state; an invalid
    // handle returns `false`.
    let is_hung = unsafe { IsHungAppWindow(self.hwnd()) }.as_bool();

    if !is_hung {
      // SAFETY: Posting a message has no memory-safety requirements; an
      // invalid handle makes the call fail.
      let posted = unsafe {
        PostMessageW(
          self.hwnd(),
          WM_SYSCOMMAND,
          WPARAM(SC_MINIMIZE as usize),
          LPARAM(0),
        )
      };

      // Posting fails for windows of higher integrity without UI access.
      if posted.is_ok() {
        return Ok(());
      }
    }

    self.force_minimize()
  }

  /// Minimizes the window directly through the system.
  fn force_minimize(&self) -> crate::Result<()> {
    // SAFETY: `ShowWindowAsync` has no memory-safety requirements; an
    // invalid handle makes the call fail.
    unsafe { ShowWindowAsync(self.hwnd(), SW_MINIMIZE).ok() }?;
    Ok(())
  }

  /// Implements [`NativeWindow::maximize`].
  pub(crate) fn maximize(&self) -> crate::Result<()> {
    // SAFETY: `ShowWindowAsync` has no memory-safety requirements; an
    // invalid handle makes the call fail.
    unsafe { ShowWindowAsync(self.hwnd(), SW_MAXIMIZE).ok() }?;
    Ok(())
  }

  /// Implements [`NativeWindow::focus`].
  pub(crate) fn focus(&self) -> crate::Result<()> {
    let input = [INPUT {
      r#type: INPUT_MOUSE,
      Anonymous: INPUT_0 {
        mi: MOUSEINPUT {
          dwExtraInfo: FOREGROUND_INPUT_IDENTIFIER as usize,
          ..Default::default()
        },
      },
    }];

    // Bypass restriction for setting the foreground window by sending an
    // input to our own process first.
    // SAFETY: `input` is a live array holding one `INPUT`, and the size
    // passed is that of `INPUT`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    unsafe {
      SendInput(&input, std::mem::size_of::<INPUT>() as i32)
    };

    // Set as the foreground window.
    // SAFETY: `SetForegroundWindow` has no memory-safety requirements; an
    // invalid handle makes the call fail.
    unsafe { SetForegroundWindow(self.hwnd()) }.ok()?;

    Ok(())
  }

  /// Implements [`NativeWindow::close`].
  pub(crate) fn close(&self) -> crate::Result<()> {
    // SAFETY: `SendNotifyMessageW` is given no `WPARAM`/`LPARAM` payload,
    // so no pointers cross the call; an invalid handle makes it fail.
    unsafe { SendNotifyMessageW(self.hwnd(), WM_CLOSE, None, None) }?;
    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::hwnd`].
  pub(crate) fn hwnd(&self) -> HWND {
    HWND(self.handle)
  }

  /// Implements [`NativeWindowWindowsExt::class_name`].
  pub(crate) fn class_name(&self) -> crate::Result<String> {
    let mut buffer = [0u16; 256];
    // SAFETY: `GetClassNameW` writes at most `buffer.len()` UTF-16 units
    // into the live stack buffer `buffer`.
    let result = unsafe { GetClassNameW(self.hwnd(), &mut buffer) };

    if result == 0 {
      return Err(windows::core::Error::from_win32().into());
    }

    #[allow(clippy::cast_sign_loss)]
    let class_name = String::from_utf16_lossy(&buffer[..result as usize]);
    Ok(class_name)
  }

  /// Implements [`NativeWindowWindowsExt::frame_with_shadows`].
  pub(crate) fn frame_with_shadows(&self) -> crate::Result<Rect> {
    let mut rect = RECT::default();

    // SAFETY: `rect` is a live `RECT` local, so the out-pointer is valid
    // for the write.
    unsafe {
      GetWindowRect(self.hwnd(), std::ptr::from_mut(&mut rect).cast())
    }?;

    Ok(Rect::from_ltrb(
      rect.left,
      rect.top,
      rect.right,
      rect.bottom,
    ))
  }

  /// Implements [`NativeWindowWindowsExt::shadow_borders`].
  // TODO: Return tuple of (left, top, right, bottom) instead of
  // `RectDelta`.
  pub(crate) fn shadow_borders(&self) -> crate::Result<RectDelta> {
    let border_pos = self.frame_with_shadows()?;
    let frame_pos = self.frame()?;

    Ok(RectDelta::new(
      LengthValue::from_px(frame_pos.left - border_pos.left),
      LengthValue::from_px(frame_pos.top - border_pos.top),
      LengthValue::from_px(border_pos.right - frame_pos.right),
      LengthValue::from_px(border_pos.bottom - frame_pos.bottom),
    ))
  }

  /// Implements [`NativeWindowWindowsExt::has_owner_window`].
  pub(crate) fn has_owner_window(&self) -> bool {
    // SAFETY: `GetWindow` only reads the window hierarchy; an invalid
    // handle returns a null handle.
    unsafe { GetWindow(self.hwnd(), GW_OWNER) }.0 != 0
  }

  /// Implements [`NativeWindowWindowsExt::has_window_style`].
  pub(crate) fn has_window_style(&self, style: WINDOW_STYLE) -> bool {
    let current_style =
      // SAFETY: `GetWindowLongPtrW` only reads the window's style; an
      // invalid handle returns 0.
      unsafe { GetWindowLongPtrW(self.hwnd(), GWL_STYLE) };

    #[allow(clippy::cast_possible_wrap)]
    let style = style.0 as isize;
    (current_style & style) != 0
  }

  /// Implements [`NativeWindowWindowsExt::has_window_style_ex`].
  pub(crate) fn has_window_style_ex(
    &self,
    style: WINDOW_EX_STYLE,
  ) -> bool {
    let current_style =
      // SAFETY: `GetWindowLongPtrW` only reads the window's style; an
      // invalid handle returns 0.
      unsafe { GetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE) };

    #[allow(clippy::cast_possible_wrap)]
    let style = style.0 as isize;
    (current_style & style) != 0
  }

  /// Implements [`NativeWindowWindowsExt::set_window_pos`].
  pub(crate) fn set_window_pos(
    &self,
    z_order: &WindowZOrder,
    rect: &Rect,
    flags: SET_WINDOW_POS_FLAGS,
  ) -> crate::Result<()> {
    let z_order_hwnd = match z_order {
      WindowZOrder::TopMost => HWND_TOPMOST,
      WindowZOrder::Top => HWND_TOP,
      WindowZOrder::Normal => HWND_NOTOPMOST,
      WindowZOrder::AfterWindow(window_id) => HWND(window_id.0),
    };

    // SAFETY: `SetWindowPos` takes plain values only and has no
    // memory-safety requirements; an invalid handle makes the call fail.
    unsafe {
      SetWindowPos(
        self.hwnd(),
        z_order_hwnd,
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
        flags,
      )
    }?;

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::show`].
  pub(crate) fn show(&self) -> crate::Result<()> {
    // SAFETY: `ShowWindowAsync` has no memory-safety requirements; an
    // invalid handle makes the call fail.
    unsafe { ShowWindowAsync(self.hwnd(), SW_SHOWNA) }.ok()?;
    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::hide`].
  pub(crate) fn hide(&self) -> crate::Result<()> {
    // SAFETY: `ShowWindowAsync` has no memory-safety requirements; an
    // invalid handle makes the call fail.
    unsafe { ShowWindowAsync(self.hwnd(), SW_HIDE) }.ok()?;
    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::restore`].
  pub(crate) fn restore(
    &self,
    outer_frame: Option<&Rect>,
  ) -> crate::Result<()> {
    match outer_frame {
      None => {
        // SAFETY: `ShowWindowAsync` has no memory-safety requirements; an
        // invalid handle makes the call fail.
        unsafe { ShowWindowAsync(self.hwnd(), SW_RESTORE) }.ok()?;
        Ok(())
      }
      Some(rect) => {
        let placement = WINDOWPLACEMENT {
          #[allow(clippy::cast_possible_truncation)]
          length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
          flags: WPF_ASYNCWINDOWPLACEMENT,
          showCmd: SW_RESTORE.0 as u32,
          rcNormalPosition: RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
          },
          ..Default::default()
        };

        // SAFETY: `placement` is a live `WINDOWPLACEMENT` whose `length`
        // field is set to its size, as the API requires.
        unsafe { SetWindowPlacement(self.hwnd(), &raw const placement) }?;
        Ok(())
      }
    }
  }

  /// Implements [`NativeWindowWindowsExt::set_cloaked`].
  pub(crate) fn set_cloaked(&self, cloaked: bool) -> crate::Result<()> {
    COM_INIT.with(|com_init| -> crate::Result<()> {
      com_init.borrow_mut().with_retry(|com| {
        let view_collection = com.application_view_collection()?;

        let mut view: Option<IApplicationView> = None;
        // SAFETY: `view_collection` is a live COM interface owned by the
        // thread's COM state, and `view` is a live local that receives
        // the out-pointer.
        unsafe {
          view_collection.get_view_for_hwnd(self.hwnd().0, &raw mut view)
        }
        .ok()?;

        let view = view.ok_or_else(|| {
          crate::Error::Platform(
            "Unable to get application view by window handle.".to_string(),
          )
        })?;

        // Ref: https://github.com/Ciantic/AltTabAccessor/issues/1#issuecomment-1426877843
        // SAFETY: `view` is a live COM interface obtained above, and the
        // arguments are plain integers.
        unsafe { view.set_cloak(1, if cloaked { 2 } else { 0 }) }
          .ok()
          .map_err(|_| {
            crate::Error::Platform("Failed to cloak window.".to_string())
          })
      })
    })
  }

  /// Implements [`NativeWindowWindowsExt::mark_fullscreen`].
  pub(crate) fn mark_fullscreen(
    &self,
    fullscreen: bool,
  ) -> crate::Result<()> {
    COM_INIT.with(|com_init| -> crate::Result<()> {
      com_init.borrow_mut().with_retry(|com| {
        let taskbar_list = com.taskbar_list()?;

        // SAFETY: `taskbar_list` is a live COM interface owned by this
        // thread's COM state; the window handle is passed by value.
        unsafe {
          taskbar_list.MarkFullscreenWindow(self.hwnd(), fullscreen)
        }?;

        Ok(())
      })
    })
  }

  /// Implements [`NativeWindowWindowsExt::set_taskbar_visibility`].
  pub(crate) fn set_taskbar_visibility(
    &self,
    visible: bool,
  ) -> crate::Result<()> {
    COM_INIT.with(|com_init| -> crate::Result<()> {
      com_init.borrow_mut().with_retry(|com| {
        let taskbar_list = com.taskbar_list()?;

        if visible {
          // SAFETY: `taskbar_list` is a live COM interface owned by this
          // thread's COM state; the window handle is passed by value.
          unsafe { taskbar_list.AddTab(self.hwnd())? };
        } else {
          // SAFETY: `taskbar_list` is a live COM interface owned by this
          // thread's COM state; the window handle is passed by value.
          unsafe { taskbar_list.DeleteTab(self.hwnd())? };
        }

        Ok(())
      })
    })
  }

  /// Implements [`NativeWindowWindowsExt::add_window_style_ex`].
  pub(crate) fn add_window_style_ex(&self, style: WINDOW_EX_STYLE) {
    let current_style =
      // SAFETY: `GetWindowLongPtrW` only reads the window's style; an
      // invalid handle returns 0.
      unsafe { GetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE) };

    #[allow(clippy::cast_possible_wrap)]
    if current_style & style.0 as isize == 0 {
      let new_style = current_style | style.0 as isize;

      // SAFETY: `SetWindowLongPtrW` takes plain values only; an invalid
      // handle makes the call fail without side effects.
      unsafe { SetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE, new_style) };
    }
  }

  /// Implements [`NativeWindowWindowsExt::set_z_order`].
  pub(crate) fn set_z_order(
    &self,
    z_order: &WindowZOrder,
  ) -> crate::Result<()> {
    let z_order_hwnd = match z_order {
      WindowZOrder::TopMost => HWND_TOPMOST,
      WindowZOrder::Top => HWND_TOP,
      WindowZOrder::Normal => HWND_NOTOPMOST,
      WindowZOrder::AfterWindow(window_id) => HWND(window_id.0),
    };

    let flags = SWP_NOACTIVATE
      | SWP_NOCOPYBITS
      | SWP_ASYNCWINDOWPOS
      | SWP_SHOWWINDOW
      | SWP_NOMOVE
      | SWP_NOSIZE;

    // SAFETY: `SetWindowPos` takes plain values only and has no
    // memory-safety requirements; an invalid handle makes the call fail.
    unsafe { SetWindowPos(self.hwnd(), z_order_hwnd, 0, 0, 0, 0, flags) }?;

    // Z-order can sometimes still be incorrect after the above call.
    let handle = self.handle;
    task::spawn(async move {
      tokio::time::sleep(Duration::from_millis(10)).await;
      // SAFETY: `SetWindowPos` takes plain values only. The window may
      // have been destroyed during the delay, in which case the call
      // fails and the error is deliberately ignored.
      let _ = unsafe {
        SetWindowPos(HWND(handle), z_order_hwnd, 0, 0, 0, 0, flags)
      };
    });

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::set_title_bar_visibility`].
  pub(crate) fn set_title_bar_visibility(
    &self,
    visible: bool,
  ) -> crate::Result<()> {
    // SAFETY: `GetWindowLongPtrW` only reads the window's style; an
    // invalid handle returns 0.
    let style = unsafe { GetWindowLongPtrW(self.hwnd(), GWL_STYLE) };

    #[allow(clippy::cast_possible_wrap)]
    let new_style = if visible {
      style | (WS_DLGFRAME.0 as isize)
    } else {
      style & !(WS_DLGFRAME.0 as isize)
    };

    if new_style != style {
      // SAFETY: `SetWindowLongPtrW` and `SetWindowPos` take plain values
      // only; an invalid handle makes them fail.
      unsafe {
        SetWindowLongPtrW(self.hwnd(), GWL_STYLE, new_style);
        SetWindowPos(
          self.hwnd(),
          HWND_NOTOPMOST,
          0,
          0,
          0,
          0,
          SWP_FRAMECHANGED
            | SWP_NOMOVE
            | SWP_NOSIZE
            | SWP_NOZORDER
            | SWP_NOOWNERZORDER
            | SWP_NOACTIVATE
            | SWP_NOCOPYBITS
            | SWP_NOSENDCHANGING
            | SWP_ASYNCWINDOWPOS,
        )?;
      }
    }

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::set_border_color`].
  pub(crate) fn set_border_color(
    &self,
    color: Option<&Color>,
  ) -> crate::Result<()> {
    let bgr = match color {
      Some(color) => color.to_bgr(),
      None => DWMWA_COLOR_NONE,
    };

    // SAFETY: `bgr` is a live `u32` and the size passed matches it, as
    // `DWMWA_BORDER_COLOR` requires.
    unsafe {
      #[allow(clippy::cast_possible_truncation)]
      DwmSetWindowAttribute(
        self.hwnd(),
        DWMWA_BORDER_COLOR,
        std::ptr::from_ref(&bgr).cast(),
        std::mem::size_of::<u32>() as u32,
      )?;
    }

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::set_corner_style`].
  pub(crate) fn set_corner_style(
    &self,
    corner_style: &CornerStyle,
  ) -> crate::Result<()> {
    let corner_preference = match corner_style {
      CornerStyle::Default => DWMWCP_DEFAULT,
      CornerStyle::Square => DWMWCP_DONOTROUND,
      CornerStyle::Rounded => DWMWCP_ROUND,
      CornerStyle::SmallRounded => DWMWCP_ROUNDSMALL,
    };

    // SAFETY: `corner_preference.0` is a live `i32` and the size passed
    // matches it, as `DWMWA_WINDOW_CORNER_PREFERENCE` requires.
    unsafe {
      #[allow(clippy::cast_possible_truncation)]
      DwmSetWindowAttribute(
        self.hwnd(),
        DWMWA_WINDOW_CORNER_PREFERENCE,
        std::ptr::from_ref(&(corner_preference.0)).cast(),
        std::mem::size_of::<i32>() as u32,
      )?;
    }

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::set_transparency`].
  pub(crate) fn set_transparency(
    &self,
    opacity_value: &OpacityValue,
  ) -> crate::Result<()> {
    // Make the window layered if it isn't already.
    self.add_window_style_ex(WS_EX_LAYERED);

    // SAFETY: `SetLayeredWindowAttributes` takes plain values only; an
    // invalid handle makes the call fail.
    unsafe {
      SetLayeredWindowAttributes(
        self.hwnd(),
        None,
        opacity_value.to_alpha(),
        LWA_ALPHA,
      )?;
    }

    Ok(())
  }

  /// Implements [`NativeWindowWindowsExt::adjust_transparency`].
  pub(crate) fn adjust_transparency(
    &self,
    opacity_delta: &Delta<OpacityValue>,
  ) -> crate::Result<()> {
    let mut alpha = u8::MAX;
    let mut flag = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();

    // SAFETY: `alpha` and `flag` are live locals, so the out-pointers are
    // valid for the writes.
    unsafe {
      GetLayeredWindowAttributes(
        self.hwnd(),
        None,
        Some(&raw mut alpha),
        Some(&raw mut flag),
      )?;
    }

    if flag.contains(LWA_COLORKEY) {
      return Err(crate::Error::Platform(
        "Window uses color key for its transparency and cannot be adjusted."
          .to_string(),
      ));
    }

    let target_alpha = if opacity_delta.is_negative {
      alpha.saturating_sub(opacity_delta.inner.to_alpha())
    } else {
      alpha.saturating_add(opacity_delta.inner.to_alpha())
    };

    self.set_transparency(&OpacityValue::from_alpha(target_alpha))
  }

  /// Whether the window is cloaked. For some UWP apps, `WS_VISIBLE` will
  /// be present even if the window isn't actually visible. The
  /// `DWMWA_CLOAKED` attribute is used to check whether these apps are
  /// visible.
  pub(crate) fn is_cloaked(&self) -> crate::Result<bool> {
    Ok(self.cloak_flags()? != 0)
  }

  /// Gets the window's `DWMWA_CLOAKED` flags (e.g. `DWM_CLOAKED_APP` or
  /// `DWM_CLOAKED_SHELL`); 0 if the window isn't cloaked.
  fn cloak_flags(&self) -> crate::Result<u32> {
    let mut cloaked = 0u32;

    // SAFETY: `cloaked` is a live `u32` and the size passed matches it,
    // as `DWMWA_CLOAKED` requires.
    unsafe {
      #[allow(clippy::cast_possible_truncation)]
      DwmGetWindowAttribute(
        self.hwnd(),
        DWMWA_CLOAKED,
        std::ptr::from_mut::<u32>(&mut cloaked).cast(),
        std::mem::size_of::<u32>() as u32,
      )
    }?;

    Ok(cloaked)
  }
}

impl PartialEq for NativeWindow {
  fn eq(&self, other: &Self) -> bool {
    self.handle == other.handle
  }
}

impl Eq for NativeWindow {}

impl From<NativeWindow> for crate::NativeWindow {
  fn from(window: NativeWindow) -> Self {
    crate::NativeWindow { inner: window }
  }
}

/// Implements [`Dispatcher::visible_windows`].
pub(crate) fn visible_windows(
  _: &Dispatcher,
) -> crate::Result<Vec<crate::NativeWindow>> {
  Ok(
    top_level_windows()?
      .into_iter()
      .filter(|window| window.is_visible().unwrap_or(false))
      .collect(),
  )
}

/// Includes hidden and cloaked windows for crash recovery.
pub(crate) fn top_level_windows() -> crate::Result<Vec<crate::NativeWindow>>
{
  let mut handles: Vec<isize> = Vec::new();

  #[allow(clippy::items_after_statements)]
  extern "system" fn visible_windows_proc(
    handle: HWND,
    data: LPARAM,
  ) -> BOOL {
    let handles = data.0 as *mut Vec<isize>;
    // SAFETY: `data` was created from the `Vec` borrowed in
    // `top_level_windows`, which stays alive and exclusively borrowed
    // while `EnumWindows` runs this callback synchronously on the same
    // thread.
    unsafe { (*handles).push(handle.0) };
    true.into()
  }

  // SAFETY: The callback has the signature `EnumWindows` expects, and the
  // pointer passed to it is valid for the whole synchronous enumeration.
  unsafe {
    EnumWindows(
      Some(visible_windows_proc),
      LPARAM(std::ptr::from_mut(&mut handles) as _),
    )
  }?;

  Ok(
    handles
      .into_iter()
      .map(NativeWindow::new)
      .map(Into::into)
      .collect(),
  )
}

/// Implements [`Dispatcher::focused_window`].
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn focused_window(
  _: &Dispatcher,
) -> crate::Result<crate::NativeWindow> {
  // SAFETY: `GetForegroundWindow` has no preconditions.
  let handle = unsafe { GetForegroundWindow() };
  Ok(NativeWindow::new(handle.0).into())
}

/// Implements [`Dispatcher::window_from_point`].
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn window_from_point(
  point: &Point,
  _: &Dispatcher,
) -> crate::Result<Option<crate::NativeWindow>> {
  let point = POINT {
    x: point.x,
    y: point.y,
  };

  // SAFETY: `WindowFromPoint` takes the `POINT` by value and has no other
  // preconditions.
  let handle = unsafe { WindowFromPoint(point) };
  if handle.0 == 0 {
    return Ok(None);
  }

  // SAFETY: `GetAncestor` only reads the window hierarchy; an invalid
  // handle returns a null handle.
  let root = unsafe { GetAncestor(handle, GA_ROOT) };
  if root.0 == 0 {
    return Ok(None);
  }

  Ok(Some(NativeWindow::new(root.0).into()))
}

/// Implements [`Dispatcher::reset_focus`].
pub(crate) fn reset_focus(_dispatcher: &Dispatcher) -> crate::Result<()> {
  desktop_window().focus()
}

/// Gets the `NativeWindow` instance of the desktop window.
///
/// This is the explorer.exe wallpaper window (i.e. "Progman"). If
/// explorer.exe isn't running, then default to the desktop window below
/// the wallpaper window.
#[must_use]
fn desktop_window() -> NativeWindow {
  // SAFETY: `GetShellWindow` and `GetDesktopWindow` have no
  // preconditions.
  let handle = match unsafe { GetShellWindow() } {
    HWND(0) => unsafe { GetDesktopWindow() },
    handle => handle,
  };

  NativeWindow::new(handle.0)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn posts_first_minimize_request() {
    let mut tracker = MinimizeTracker::default();

    assert_eq!(tracker.next_action(Instant::now()), MinimizeAction::Post);
  }

  #[test]
  fn does_not_repeat_pending_request() {
    let mut tracker = MinimizeTracker::default();
    let start = Instant::now();

    assert_eq!(tracker.next_action(start), MinimizeAction::Post);
    assert_eq!(
      tracker.next_action(start + Duration::from_millis(100)),
      MinimizeAction::Wait
    );
    assert_eq!(
      tracker.next_action(start + Duration::from_millis(499)),
      MinimizeAction::Wait
    );
  }

  #[test]
  fn forces_minimize_when_request_does_not_take_effect() {
    let mut tracker = MinimizeTracker::default();
    let start = Instant::now();

    tracker.next_action(start);

    assert_eq!(
      tracker.next_action(start + MINIMIZE_GRACE),
      MinimizeAction::Force
    );

    // The forced request is pending for another grace period.
    assert_eq!(
      tracker
        .next_action(start + MINIMIZE_GRACE + Duration::from_millis(1)),
      MinimizeAction::Wait
    );
  }

  #[test]
  fn posts_again_once_cleared() {
    let mut tracker = MinimizeTracker::default();
    let start = Instant::now();

    tracker.next_action(start);
    tracker.clear();

    assert_eq!(
      tracker.next_action(start + Duration::from_millis(1)),
      MinimizeAction::Post
    );
  }
}
