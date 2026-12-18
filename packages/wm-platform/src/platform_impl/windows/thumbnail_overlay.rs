//! Windows implementation of the thumbnail overlay.
//!
//! See [`crate::thumbnail_overlay`](crate::thumbnail_overlay) for the
//! public API.

use std::{
  marker::PhantomData,
  sync::{Mutex, PoisonError},
};

use windows::{
  core::{w, PCWSTR},
  Win32::{
    Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Dwm::{
      DwmFlush, DwmGetCompositionTimingInfo, DwmRegisterThumbnail,
      DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
      DWM_THUMBNAIL_PROPERTIES, DWM_TIMING_INFO, DWM_TNP_OPACITY,
      DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE,
      DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
    },
    System::{
      LibraryLoader::GetModuleHandleW,
      Performance::QueryPerformanceFrequency,
    },
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
      GetSystemMetrics, GetTopWindow, GetWindow, GetWindowRect,
      PeekMessageW, RegisterClassW, SetWindowPos, ShowWindow,
      TranslateMessage, GW_HWNDNEXT, HTTRANSPARENT, HWND_TOPMOST, MSG,
      PM_REMOVE, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
      SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE,
      SW_SHOWNOACTIVATE, WM_NCHITTEST, WNDCLASSW, WS_EX_NOACTIVATE,
      WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
      WS_EX_TRANSPARENT, WS_POPUP,
    },
  },
};

use super::NativeWindow;
use crate::{Rect, ThumbnailFrame, ThumbnailId};

/// Class name of the overlay window.
const OVERLAY_CLASS_NAME: PCWSTR = w!("GlideWMThumbnailOverlay");

/// Implements [`ThumbnailOverlay`](crate::ThumbnailOverlay).
pub(crate) struct ThumbnailOverlay {
  handle: HWND,

  /// Top-left corner of the virtual screen, which the overlay's client
  /// area starts at. Thumbnail destinations are relative to it.
  origin: (i32, i32),

  /// The overlay window is bound to the thread that created it.
  _not_send: PhantomData<*const ()>,
}

impl ThumbnailOverlay {
  /// Implements [`ThumbnailOverlay::new`](crate::ThumbnailOverlay::new).
  pub(crate) fn new() -> crate::Result<Self> {
    register_overlay_class()?;

    let bounds = virtual_screen_bounds();

    // SAFETY: The window class is registered above, and all pointer
    // arguments are either null or point to static strings.
    // `GetModuleHandleW` with no module name returns the handle of the
    // current executable, which is always valid.
    let handle = unsafe {
      CreateWindowExW(
        WS_EX_NOREDIRECTIONBITMAP
          | WS_EX_TRANSPARENT
          | WS_EX_TOPMOST
          | WS_EX_TOOLWINDOW
          | WS_EX_NOACTIVATE,
        OVERLAY_CLASS_NAME,
        PCWSTR::null(),
        WS_POPUP,
        bounds.x(),
        bounds.y(),
        bounds.width(),
        bounds.height(),
        None,
        None,
        GetModuleHandleW(None)?,
        None,
      )
    };

    if handle.0 == 0 {
      return Err(crate::Error::Platform(
        "Failed to create thumbnail overlay window.".to_string(),
      ));
    }

    // SAFETY: `handle` is a valid window that was created above.
    unsafe { ShowWindow(handle, SW_SHOWNOACTIVATE) };

    Ok(Self {
      handle,
      origin: (bounds.x(), bounds.y()),
      _not_send: PhantomData,
    })
  }

  /// Implements
  /// [`ThumbnailOverlay::sync_bounds`](crate::ThumbnailOverlay::sync_bounds).
  pub(crate) fn sync_bounds(&mut self) -> crate::Result<()> {
    let bounds = virtual_screen_bounds();

    // SAFETY: `self.handle` is a valid window owned by this thread.
    unsafe {
      SetWindowPos(
        self.handle,
        HWND_TOPMOST,
        bounds.x(),
        bounds.y(),
        bounds.width(),
        bounds.height(),
        SWP_NOACTIVATE,
      )
    }?;

    self.origin = (bounds.x(), bounds.y());

    Ok(())
  }

  /// Implements
  /// [`ThumbnailOverlay::register`](crate::ThumbnailOverlay::register).
  pub(crate) fn register(
    &mut self,
    source: isize,
  ) -> crate::Result<ThumbnailId> {
    // SAFETY: Both handles are window handles; DWM validates them and
    // returns an error for invalid ones.
    let id = unsafe { DwmRegisterThumbnail(self.handle, HWND(source)) }?;

    Ok(ThumbnailId(id))
  }

  /// Implements
  /// [`ThumbnailOverlay::update`](crate::ThumbnailOverlay::update).
  pub(crate) fn update(
    &self,
    id: ThumbnailId,
    frame: &ThumbnailFrame,
  ) -> crate::Result<()> {
    let (origin_x, origin_y) = self.origin;

    let destination = RECT {
      left: frame.destination.left - origin_x,
      top: frame.destination.top - origin_y,
      right: frame.destination.right - origin_x,
      bottom: frame.destination.bottom - origin_y,
    };

    let source = RECT {
      left: frame.source.left,
      top: frame.source.top,
      right: frame.source.right,
      bottom: frame.source.bottom,
    };

    let properties = DWM_THUMBNAIL_PROPERTIES {
      dwFlags: DWM_TNP_RECTDESTINATION
        | DWM_TNP_RECTSOURCE
        | DWM_TNP_OPACITY
        | DWM_TNP_VISIBLE
        | DWM_TNP_SOURCECLIENTAREAONLY,
      rcDestination: destination,
      rcSource: source,
      opacity: frame.opacity,
      fVisible: BOOL::from(frame.is_visible),
      fSourceClientAreaOnly: BOOL::from(false),
    };

    // SAFETY: `properties` is a valid, fully initialized struct that
    // outlives the call.
    unsafe { DwmUpdateThumbnailProperties(id.0, &raw const properties) }?;

    Ok(())
  }

  /// Implements
  /// [`ThumbnailOverlay::unregister`](crate::ThumbnailOverlay::unregister).
  // LINT: Thumbnails belong to the overlay, so the method is scoped to
  // it even though DWM identifies thumbnails by ID alone.
  #[allow(clippy::unused_self)]
  pub(crate) fn unregister(
    &mut self,
    id: ThumbnailId,
  ) -> crate::Result<()> {
    // SAFETY: DWM validates the thumbnail ID and returns an error for
    // unknown ones.
    unsafe { DwmUnregisterThumbnail(id.0) }?;

    Ok(())
  }

  /// Implements
  /// [`ThumbnailOverlay::pump_messages`](crate::ThumbnailOverlay::pump_messages).
  // LINT: Messages are processed for the overlay's thread, which the
  // overlay is bound to.
  #[allow(clippy::unused_self)]
  pub(crate) fn pump_messages(&self) {
    let mut msg = MSG::default();

    // SAFETY: `msg` is a valid, writable `MSG` for every call.
    unsafe {
      while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
        let _ = TranslateMessage(&raw const msg);
        DispatchMessageW(&raw const msg);
      }
    }
  }

  /// Implements
  /// [`ThumbnailOverlay::refresh_period`](crate::ThumbnailOverlay::refresh_period).
  pub(crate) fn refresh_period(&self) -> Option<std::time::Duration> {
    let mut info = DWM_TIMING_INFO {
      cbSize: u32::try_from(std::mem::size_of::<DWM_TIMING_INFO>())
        .ok()?,
      ..Default::default()
    };

    // SAFETY: `info` is a valid, fully initialized struct that outlives
    // the call, and `self.handle` is a valid window owned by this thread.
    unsafe { DwmGetCompositionTimingInfo(self.handle, &raw mut info) }
      .ok()?;

    if info.qpcRefreshPeriod == 0 {
      return None;
    }

    let mut frequency = 0i64;

    // SAFETY: `frequency` is a valid, writable pointer.
    unsafe { QueryPerformanceFrequency(&raw mut frequency) }.ok()?;

    (frequency > 0).then(|| {
      // The refresh period is converted from QPC units, where a loss of
      // precision below a nanosecond doesn't matter.
      #[allow(clippy::cast_precision_loss)]
      let seconds = info.qpcRefreshPeriod as f64 / frequency as f64;

      std::time::Duration::from_secs_f64(seconds)
    })
  }
}

impl Drop for ThumbnailOverlay {
  fn drop(&mut self) {
    // SAFETY: `self.handle` is a valid window owned by this thread (the
    // type is `!Send`).
    if let Err(err) = unsafe { DestroyWindow(self.handle) } {
      tracing::warn!("Failed to destroy thumbnail overlay: {err}");
    }
  }
}

/// Implements [`dwm_flush`](crate::dwm_flush).
pub(crate) fn dwm_flush() -> crate::Result<()> {
  // SAFETY: `DwmFlush` takes no arguments and has no preconditions.
  unsafe { DwmFlush() }?;

  Ok(())
}

/// Maximum number of windows that [`top_level_z_order`] visits. Guards
/// against a z-order that changes while it's walked.
const MAX_Z_ORDER_WINDOWS: usize = 4096;

/// Implements [`top_level_z_order`](crate::top_level_z_order).
pub(crate) fn top_level_z_order() -> Vec<isize> {
  let mut order = Vec::new();

  // SAFETY: Passing no parent returns the topmost window of the z-order.
  // Invalid handles make the calls return a null handle instead of being
  // dereferenced.
  let mut current = unsafe { GetTopWindow(None) };

  while current.0 != 0 && order.len() < MAX_Z_ORDER_WINDOWS {
    order.push(current.0);

    // SAFETY: `current` was returned by the system; if the window was
    // destroyed in the meantime, the call returns a null handle.
    current = unsafe { GetWindow(current, GW_HWNDNEXT) };
  }

  order
}

/// Implements [`window_frame`](crate::window_frame).
pub(crate) fn window_frame(handle: isize) -> Option<Rect> {
  let mut rect = RECT::default();

  // SAFETY: `rect` is a valid, writable `RECT`. Invalid handles make the
  // call fail instead of reading or writing out of bounds.
  let is_read =
    unsafe { GetWindowRect(HWND(handle), &raw mut rect) }.is_ok();

  is_read
    .then(|| Rect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom))
}

/// Implements [`is_window_cloaked`](crate::is_window_cloaked).
pub(crate) fn is_window_cloaked(handle: isize) -> bool {
  NativeWindow::new(handle).is_cloaked().unwrap_or(false)
}

/// Bounds of the virtual screen (the bounding box of all monitors).
fn virtual_screen_bounds() -> Rect {
  // SAFETY: `GetSystemMetrics` has no preconditions.
  unsafe {
    Rect::from_xy(
      GetSystemMetrics(SM_XVIRTUALSCREEN),
      GetSystemMetrics(SM_YVIRTUALSCREEN),
      GetSystemMetrics(SM_CXVIRTUALSCREEN),
      GetSystemMetrics(SM_CYVIRTUALSCREEN),
    )
  }
}

/// Whether the overlay's window class is registered. Registration is
/// retried by the next overlay if it failed, so that a transient failure
/// doesn't disable animations for the rest of the process.
static IS_CLASS_REGISTERED: Mutex<bool> = Mutex::new(false);

/// Registers the overlay's window class once per process.
///
/// Returns an error if the class couldn't be registered, in which case the
/// registration is attempted again on the next call.
fn register_overlay_class() -> crate::Result<()> {
  let mut is_registered = IS_CLASS_REGISTERED
    .lock()
    .unwrap_or_else(PoisonError::into_inner);

  if *is_registered {
    return Ok(());
  }

  // SAFETY: Passing no module name returns the handle of the current
  // process's executable, which stays valid for the process's lifetime.
  let instance = unsafe { GetModuleHandleW(None) }?;

  let class = WNDCLASSW {
    lpszClassName: OVERLAY_CLASS_NAME,
    lpfnWndProc: Some(overlay_window_proc),
    hInstance: instance.into(),
    ..Default::default()
  };

  // SAFETY: `class` is a valid, fully initialized struct whose class
  // name points to a static string.
  if unsafe { RegisterClassW(&raw const class) } == 0 {
    return Err(windows::core::Error::from_win32().into());
  }

  *is_registered = true;

  Ok(())
}

/// Window procedure of the overlay window.
///
/// The overlay is transparent to hit tests, so that clicks during an
/// animation reach the windows below it.
unsafe extern "system" fn overlay_window_proc(
  handle: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  if message == WM_NCHITTEST {
    #[allow(clippy::cast_possible_wrap)]
    return LRESULT(HTTRANSPARENT as isize);
  }

  DefWindowProcW(handle, message, wparam, lparam)
}
