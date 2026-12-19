//! Top-level thumbnail host windows for scenario B.
//!
//! A host is one click-through, non-activating overlay window
//! (`WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE |
//! WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP`) that owns a set of DWM
//! thumbnails of foreign fixture windows, mirroring the production
//! thumbnail overlay in `packages/wm-platform`. All methods must run on
//! the thread that created the host, and [`ThumbnailHost::destroy`] must
//! be called there too.
//!
//! Around the hosts the module provides what scenario B needs:
//! batched movement of several hosts ([`move_hosts_batch`]), a message
//! pump that counts dispatched messages ([`pump_messages`]), the top-level
//! z-order ([`top_level_z_order`]) used to register thumbnails in the
//! windows' stacking order, and region-based clipping
//! ([`ThumbnailHost::set_clip`]).

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context};
use windows::{
  core::{w, PCWSTR},
  Win32::{
    Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::{
      Dwm::{
        DwmRegisterThumbnail, DwmUnregisterThumbnail,
        DwmUpdateThumbnailProperties, DWM_THUMBNAIL_PROPERTIES,
        DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_VISIBLE,
      },
      Gdi::{
        BeginPaint, ClientToScreen, CreateRectRgn, DeleteObject, EndPaint,
        EqualRgn, GetWindowRgn, SetWindowRgn, HGDIOBJ, HRGN, PAINTSTRUCT,
        RGN_ERROR,
      },
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
      BeginDeferWindowPos, CreateWindowExW, DefWindowProcW,
      DeferWindowPos, DestroyWindow, DispatchMessageW, EndDeferWindowPos,
      GetClientRect, GetTopWindow, GetWindow, GetWindowRect, PeekMessageW,
      RegisterClassW, SetWindowPos, ShowWindow, TranslateMessage,
      GW_HWNDNEXT, HTTRANSPARENT, HWND_TOPMOST, MA_NOACTIVATE, MSG,
      PM_REMOVE, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
      SWP_NOZORDER, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, WM_ERASEBKGND,
      WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WNDCLASSW,
      WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
      WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
    },
  },
};

use crate::fixtures::{TEST_AREA_HEIGHT, TEST_AREA_WIDTH};

/// Class name of the host windows.
const HOST_CLASS_NAME: PCWSTR = w!("GlideWMProbeV2ThumbnailHost");

/// Maximum number of top-level windows visited by [`top_level_z_order`].
///
/// Guards against a z-order that changes while it is walked.
const MAX_Z_ORDER_WINDOWS: usize = 4096;

/// Whether the host window class has been registered in this process.
static HOST_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

/// One overlay window hosting the thumbnails of a workspace.
///
/// The window is created at the host rectangle, which is the fixed monitor
/// viewport of the host: the whole monitor with `fullscreen`, or the
/// shared test area centered inside it otherwise. The window is moved
/// during a slide, so [`ThumbnailHost::world_rect`] is the rectangle to
/// clip against the viewport.
#[derive(Debug)]
pub struct ThumbnailHost {
  /// The host window, owned by the creating thread.
  window: HWND,

  /// Fixed monitor viewport the host content is clipped to.
  viewport: RECT,

  /// Current top-left corner of the host, in virtual-screen coordinates.
  origin: (i32, i32),

  /// Size of the host window, which a move never changes.
  size: (i32, i32),

  /// Thumbnail IDs owned by this host, in registration order (the last
  /// registered one is drawn on top by DWM).
  thumbnails: Vec<isize>,

  /// Destination rect of each thumbnail, parallel to `thumbnails`.
  destinations: Vec<RECT>,

  /// Region currently applied to the window, if any.
  clip: Option<RECT>,

  /// Whether the window is currently shown.
  visible: bool,

  /// Whether the window was torn down already.
  destroyed: bool,
}

impl ThumbnailHost {
  /// Creates a host confined to `monitor` (or to the whole monitor when
  /// `fullscreen` is set).
  ///
  /// The host mirrors the production overlay: topmost, click-through,
  /// never activated and never shown in Alt+Tab. It owns no thumbnails
  /// until [`register`](Self::register) is called.
  ///
  /// # Errors
  ///
  /// Returns an error when the monitor rectangle is empty, the window
  /// class cannot be registered, the window cannot be created or the
  /// created window is not borderless.
  pub fn create(monitor: RECT, fullscreen: bool) -> anyhow::Result<Self> {
    register_host_class()?;

    let host_rect = host_rect_for(monitor, fullscreen)?;
    let width = host_rect.right - host_rect.left;
    let height = host_rect.bottom - host_rect.top;

    // SAFETY: The class was registered above, the module instance belongs
    // to this process and every handle stays on this thread.
    let window = unsafe {
      let instance = GetModuleHandleW(None)
        .map_err(|err| anyhow::anyhow!("GetModuleHandleW: {err}"))?;

      let window = CreateWindowExW(
        WS_EX_TOPMOST
          | WS_EX_TRANSPARENT
          | WS_EX_NOACTIVATE
          | WS_EX_TOOLWINDOW
          | WS_EX_NOREDIRECTIONBITMAP,
        HOST_CLASS_NAME,
        w!("wa2-thumbnail-host"),
        WS_POPUP | WS_VISIBLE,
        host_rect.left,
        host_rect.top,
        width,
        height,
        None,
        None,
        instance,
        None,
      );

      if window.0 == 0 {
        bail!(
          "CreateWindowExW(thumbnail host) failed: {}",
          windows::core::Error::from_win32()
        );
      }

      // Pin the host to the topmost band. `SWP_NOACTIVATE` keeps it from
      // taking focus.
      if let Err(err) = SetWindowPos(
        window,
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
      ) {
        let _ = DestroyWindow(window);
        return Err(err).context("raise thumbnail host");
      }

      let _ = ShowWindow(window, SW_SHOWNOACTIVATE);

      window
    };

    // Thumbnail destinations and window regions are expressed in client
    // coordinates, so the host must have no non-client area.
    if let Err(err) = verify_borderless(window) {
      // SAFETY: The window was created on this thread and is destroyed
      // exactly once.
      let _ = unsafe { DestroyWindow(window) };
      return Err(err);
    }

    Ok(Self {
      window,
      viewport: host_rect,
      origin: (host_rect.left, host_rect.top),
      size: (width, height),
      thumbnails: Vec::new(),
      destinations: Vec::new(),
      clip: None,
      visible: true,
      destroyed: false,
    })
  }

  /// The host window handle.
  #[must_use]
  pub const fn window(&self) -> HWND {
    self.window
  }

  /// Fixed monitor viewport of the host, in virtual-screen coordinates.
  #[must_use]
  pub const fn viewport(&self) -> RECT {
    self.viewport
  }

  /// Current top-left corner of the host, in virtual-screen coordinates.
  #[must_use]
  pub const fn origin(&self) -> (i32, i32) {
    self.origin
  }

  /// Current host rectangle, in virtual-screen coordinates.
  #[must_use]
  pub fn world_rect(&self) -> RECT {
    world_rect(self.origin, self.size)
  }

  /// Converts a virtual-screen rect into the host's current client
  /// coordinates.
  #[must_use]
  pub fn local_rect(&self, world: RECT) -> RECT {
    to_local(world, self.origin)
  }

  /// Region currently applied to the window, if any (host-local).
  #[must_use]
  pub const fn clip(&self) -> Option<RECT> {
    self.clip
  }

  /// Whether the window is currently shown.
  #[must_use]
  pub const fn is_visible(&self) -> bool {
    self.visible
  }

  /// Number of thumbnails registered on this host.
  #[must_use]
  pub fn thumbnail_count(&self) -> usize {
    self.thumbnails.len()
  }

  /// Registers the thumbnail of `source`, drawn at `destination`
  /// (host-relative).
  ///
  /// The destination is set once with `DWM_TNP_RECTDESTINATION |
  /// DWM_TNP_VISIBLE | DWM_TNP_OPACITY` at full opacity. DWM draws the
  /// thumbnail that was registered last on top, so callers that care about
  /// stacking must register in the windows' z-order from bottom to top
  /// (see [`top_level_z_order`]).
  ///
  /// # Errors
  ///
  /// Returns an error when the host is gone, `source` is a null handle,
  /// the thumbnail cannot be registered, or its properties cannot be
  /// set. A thumbnail whose properties cannot be set is unregistered
  /// again.
  pub fn register(
    &mut self,
    source: HWND,
    destination: RECT,
  ) -> anyhow::Result<()> {
    self.ensure_alive()?;
    anyhow::ensure!(source.0 != 0, "cannot register a null source window");

    // SAFETY: Both handles are windows; DWM validates them and returns an
    // error for invalid ones.
    let id = unsafe { DwmRegisterThumbnail(self.window, source) }
      .map_err(|err| anyhow::anyhow!("DwmRegisterThumbnail: {err}"))?;

    if let Err(err) = set_thumbnail_properties(id, destination) {
      // SAFETY: `id` was returned by `DwmRegisterThumbnail` above and is
      // released exactly once.
      let _ = unsafe { DwmUnregisterThumbnail(id) };
      return Err(err.context("set initial thumbnail properties"));
    }

    self.thumbnails.push(id);
    self.destinations.push(destination);
    Ok(())
  }

  /// Updates the destination rect of the `index`-th registered thumbnail.
  ///
  /// Visibility and opacity stay as they were set by
  /// [`register`](Self::register).
  ///
  /// # Errors
  ///
  /// Returns an error when the host is gone, no thumbnail is registered at
  /// `index`, or DWM rejects the update.
  pub fn update_destination(
    &mut self,
    index: usize,
    destination: RECT,
  ) -> anyhow::Result<()> {
    self.ensure_alive()?;
    let id = *self.thumbnails.get(index).ok_or_else(|| {
      anyhow::anyhow!(
        "no thumbnail at index {index} ({} registered)",
        self.thumbnails.len()
      )
    })?;
    set_thumbnail_properties(id, destination)?;
    if let Some(slot) = self.destinations.get_mut(index) {
      *slot = destination;
    }
    Ok(())
  }

  /// Destination rect of the `index`-th registered thumbnail.
  #[must_use]
  pub fn destination(&self, index: usize) -> Option<RECT> {
    self.destinations.get(index).copied()
  }

  /// Unregisters every thumbnail of the host, keeping the window alive.
  ///
  /// All thumbnails are attempted even when one fails; the first error is
  /// returned afterwards.
  ///
  /// # Errors
  ///
  /// Returns the first `DwmUnregisterThumbnail` error, e.g. for a
  /// thumbnail whose source window was destroyed.
  pub fn unregister_all(&mut self) -> anyhow::Result<()> {
    self.ensure_alive()?;

    self.destinations.clear();

    match unregister_thumbnails(&mut self.thumbnails) {
      Some(err) => Err(err),
      None => Ok(()),
    }
  }

  /// Moves the host to `(origin_x, origin_y)` in virtual-screen
  /// coordinates, as a batch of one.
  ///
  /// Size, activation and z-order are preserved. Use
  /// [`move_hosts_batch`] to move several hosts in one pass.
  ///
  /// # Errors
  ///
  /// Returns an error when the host is gone or the batched move fails.
  pub fn move_batch(
    &mut self,
    origin_x: i32,
    origin_y: i32,
  ) -> anyhow::Result<()> {
    let mut moves = [HostMove {
      host: self,
      x: origin_x,
      y: origin_y,
    }];
    move_hosts_batch(&mut moves)?;
    Ok(())
  }

  /// Clips the host content to `region` (host-local), or removes the
  /// region when `None`.
  ///
  /// `SetWindowRgn` takes ownership of the created region on success; on
  /// failure the region stays with the caller and is deleted here.
  ///
  /// # Errors
  ///
  /// Returns an error when the host is gone, the region is inverted, or
  /// the region cannot be created or applied.
  pub fn set_clip(&mut self, region: Option<RECT>) -> anyhow::Result<()> {
    self.ensure_alive()?;

    match region {
      Some(rect) => {
        anyhow::ensure!(
          rect.right >= rect.left && rect.bottom >= rect.top,
          "inverted clip region: {}x{}",
          rect.right - rect.left,
          rect.bottom - rect.top
        );

        // SAFETY: `CreateRectRgn` returns a region owned by the caller.
        let hrgn = unsafe {
          CreateRectRgn(rect.left, rect.top, rect.right, rect.bottom)
        };
        anyhow::ensure!(
          hrgn.0 != 0,
          "CreateRectRgn failed: {}",
          windows::core::Error::from_win32()
        );

        // SAFETY: `hrgn` is a valid region. On success the system owns it
        // and it must not be deleted; on failure it stays ours.
        let applied =
          unsafe { SetWindowRgn(self.window, hrgn, BOOL::from(true)) };

        if applied == 0 {
          // SAFETY: The system kept ownership of the region on failure.
          let _ = unsafe { DeleteObject(HGDIOBJ(hrgn.0)) };
          return Err(anyhow::anyhow!(
            "SetWindowRgn failed: {}",
            windows::core::Error::from_win32()
          ));
        }
      }
      None => {
        // SAFETY: A null region removes the window's region.
        let applied = unsafe {
          SetWindowRgn(self.window, HRGN::default(), BOOL::from(true))
        };
        if applied == 0 {
          return Err(anyhow::anyhow!(
            "SetWindowRgn(remove) failed: {}",
            windows::core::Error::from_win32()
          ));
        }
      }
    }

    self.clip = region;
    Ok(())
  }

  /// Shows or hides the host without changing its position, size, z-order
  /// or activation.
  ///
  /// # Errors
  ///
  /// Returns an error when the host is gone or the window cannot be
  /// repositioned.
  pub fn set_visible(&mut self, visible: bool) -> anyhow::Result<()> {
    self.ensure_alive()?;

    if self.visible == visible {
      return Ok(());
    }

    let flags = SWP_NOMOVE
      | SWP_NOSIZE
      | SWP_NOACTIVATE
      | SWP_NOZORDER
      | if visible {
        SWP_SHOWWINDOW
      } else {
        SWP_HIDEWINDOW
      };

    // SAFETY: The window belongs to this thread and the flags keep every
    // property except visibility unchanged.
    unsafe {
      SetWindowPos(self.window, HWND::default(), 0, 0, 0, 0, flags)
    }?;

    self.visible = visible;
    Ok(())
  }

  /// Whether the window's region equals `expected` (host-local).
  ///
  /// Used to verify clipping independently of what the screen shows.
  ///
  /// # Errors
  ///
  /// Returns an error when the host is gone or the comparison regions
  /// cannot be created.
  pub fn has_clip_region(&self, expected: RECT) -> anyhow::Result<bool> {
    self.ensure_alive()?;

    // SAFETY: Both regions are created and deleted in this scope.
    let expected_region = unsafe {
      CreateRectRgn(
        expected.left,
        expected.top,
        expected.right,
        expected.bottom,
      )
    };
    anyhow::ensure!(
      expected_region.0 != 0,
      "CreateRectRgn(expected) failed: {}",
      windows::core::Error::from_win32()
    );

    // SAFETY: `actual_region` is a valid region that `GetWindowRgn` fills.
    let actual_region = unsafe { CreateRectRgn(0, 0, 0, 0) };
    if actual_region.0 == 0 {
      // SAFETY: The expected region is owned by this scope.
      let _ = unsafe { DeleteObject(HGDIOBJ(expected_region.0)) };
      bail!(
        "CreateRectRgn(actual) failed: {}",
        windows::core::Error::from_win32()
      );
    }

    // SAFETY: `actual_region` is a valid region; `GetWindowRgn` copies the
    // window's region into it when one is set.
    let kind = unsafe { GetWindowRgn(self.window, actual_region) };
    // SAFETY: Both regions are live and owned by this scope.
    let equal = kind != RGN_ERROR
      && unsafe { EqualRgn(actual_region, expected_region) }.as_bool();

    // SAFETY: Both regions were created above and are deleted exactly
    // once.
    let _ = unsafe { DeleteObject(HGDIOBJ(actual_region.0)) };
    let _ = unsafe { DeleteObject(HGDIOBJ(expected_region.0)) };

    Ok(equal)
  }

  /// Destroys the host window on its owner thread.
  ///
  /// Unregisters every owned thumbnail first. All steps run even when one
  /// of them fails; the first error is returned afterwards.
  ///
  /// # Errors
  ///
  /// Returns the first error of the thumbnail unregistration or window
  /// destruction. The host is fully torn down either way.
  pub fn destroy(mut self) -> anyhow::Result<()> {
    self.teardown()
  }

  /// Releases the thumbnails and destroys the window once.
  fn teardown(&mut self) -> anyhow::Result<()> {
    if self.destroyed {
      return Ok(());
    }
    self.destroyed = true;

    let mut first_error: Option<anyhow::Error> = None;

    self.destinations.clear();

    if let Some(err) = unregister_thumbnails(&mut self.thumbnails) {
      first_error = Some(err);
    }

    if self.window.0 != 0 {
      // SAFETY: The window was created on this thread and is destroyed
      // exactly once.
      if let Err(err) = unsafe { DestroyWindow(self.window) } {
        first_error.get_or_insert_with(|| {
          anyhow::anyhow!("DestroyWindow(thumbnail host): {err}")
        });
      }
      self.window = HWND::default();
    }

    self.clip = None;
    self.visible = false;

    match first_error {
      Some(err) => Err(err),
      None => Ok(()),
    }
  }

  /// Fails when the host was torn down.
  fn ensure_alive(&self) -> anyhow::Result<()> {
    anyhow::ensure!(
      !self.destroyed && self.window.0 != 0,
      "thumbnail host is already destroyed"
    );
    Ok(())
  }
}

impl Drop for ThumbnailHost {
  /// Tears the host down when it was not destroyed explicitly.
  ///
  /// Errors are logged: a `Drop` cannot fail. [`ThumbnailHost::destroy`]
  /// is the reporting path.
  fn drop(&mut self) {
    if let Err(err) = self.teardown() {
      eprintln!("wa2: tear down thumbnail host: {err:#}");
    }
  }
}

/// One host move inside a [`move_hosts_batch`] call.
pub struct HostMove<'a> {
  /// Host to move.
  pub host: &'a mut ThumbnailHost,
  /// Target `x` in virtual-screen coordinates.
  pub x: i32,
  /// Target `y` in virtual-screen coordinates.
  pub y: i32,
}

/// What a [`move_hosts_batch`] call did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchOutcome {
  /// Number of windows positioned.
  pub windows: usize,
  /// Whether the moves went through one `BeginDeferWindowPos` batch. When
  /// the batch was not available, every window was moved with its own
  /// `SetWindowPos` call instead.
  pub batched: bool,
}

/// Moves several hosts together with `BeginDeferWindowPos` /
/// `DeferWindowPos` / `EndDeferWindowPos`.
///
/// Each host keeps its size, activation and z-order
/// (`SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER`). The hosts' recorded
/// origins are updated only after every move succeeded.
///
/// The batch is a refinement, not a requirement: when it cannot be started
/// or filled, the hosts are moved one by one with `SetWindowPos` instead
/// and [`BatchOutcome::batched`] is `false`.
///
/// # Errors
///
/// Returns an error when the list is empty, a host is gone, a fallback
/// move fails, or a fully built batch cannot be applied. A batch that
/// fails inside `DeferWindowPos` is abandoned (never applied) as the API
/// docs require.
pub fn move_hosts_batch(
  moves: &mut [HostMove<'_>],
) -> anyhow::Result<BatchOutcome> {
  anyhow::ensure!(!moves.is_empty(), "empty host batch");

  for host_move in moves.iter() {
    host_move.host.ensure_alive()?;
  }

  #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
  let count = moves.len().min(i32::MAX as usize) as i32;

  let mut batched = false;

  // SAFETY: The batch handle is only used with windows of this thread and
  // is either ended below or abandoned after a failure, as the API docs
  // require.
  if let Ok(mut handle) = unsafe { BeginDeferWindowPos(count) } {
    let mut complete = true;

    for host_move in moves.iter() {
      // SAFETY: The handle comes from `BeginDeferWindowPos`; the flags
      // keep size, activation and z-order unchanged.
      match unsafe {
        DeferWindowPos(
          handle,
          host_move.host.window,
          HWND::default(),
          host_move.x,
          host_move.y,
          0,
          0,
          SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
        )
      } {
        Ok(next) => handle = next,
        Err(_) => {
          // The docs say to abandon the batch after a failure: the windows
          // were not moved and the unended handle is released by the
          // system.
          complete = false;
          break;
        }
      }
    }

    if complete {
      // SAFETY: `handle` is the batch built above; it applies every
      // deferred move in one pass.
      unsafe { EndDeferWindowPos(handle) }.context("EndDeferWindowPos")?;
      batched = true;
    }
  }

  if !batched {
    for host_move in moves.iter() {
      // SAFETY: The window belongs to this thread; the flags keep size,
      // activation and z-order unchanged.
      unsafe {
        SetWindowPos(
          host_move.host.window,
          HWND::default(),
          host_move.x,
          host_move.y,
          0,
          0,
          SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
        )
      }
      .with_context(|| {
        format!("SetWindowPos(host {})", host_move.host.window.0)
      })?;
    }
  }

  for host_move in moves.iter_mut() {
    host_move.host.origin = (host_move.x, host_move.y);
  }

  Ok(BatchOutcome {
    windows: moves.len(),
    batched,
  })
}

/// Result of one non-blocking message pump.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PumpOutcome {
  /// Number of messages translated and dispatched.
  pub messages: usize,
  /// Whether the emergency cancel key (ESC) is down.
  pub cancel: bool,
}

/// Pumps all pending window messages without blocking.
///
/// Also polls the emergency cancel key, like
/// [`crate::compose::pump_messages`]; scenarios must stop cleanly when
/// `cancel` is set.
#[must_use]
pub fn pump_messages() -> PumpOutcome {
  let mut outcome = PumpOutcome::default();
  let mut message = MSG::default();

  // SAFETY: `message` is a valid writable `MSG`; `PeekMessageW` does not
  // block and `DispatchMessageW` receives only messages it filled in.
  unsafe {
    while PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE).as_bool() {
      outcome.messages += 1;
      let _ = TranslateMessage(&raw const message);
      DispatchMessageW(&raw const message);
    }
  }

  outcome.cancel = crate::compose::cancel_requested();
  outcome
}

/// Handles of the top-level windows, from the topmost to the bottommost.
///
/// The list is capped at [`MAX_Z_ORDER_WINDOWS`] entries, in case the
/// z-order keeps changing while it is walked.
#[must_use]
pub fn top_level_z_order() -> Vec<HWND> {
  let mut order = Vec::new();

  // SAFETY: Passing no parent returns the topmost window of the z-order.
  // Invalid handles make the calls return a null handle instead of being
  // dereferenced.
  let mut current = unsafe { GetTopWindow(None) };

  while current.0 != 0 && order.len() < MAX_Z_ORDER_WINDOWS {
    order.push(current);

    // SAFETY: `current` was returned by the system; if the window was
    // destroyed in the meantime, the call returns a null handle.
    current = unsafe { GetWindow(current, GW_HWNDNEXT) };
  }

  order
}

/// Rank of `window` in a z-order list, where `0` is the topmost window.
///
/// Returns `None` when the window is not in the list.
#[must_use]
pub fn z_rank(order: &[HWND], window: HWND) -> Option<usize> {
  order.iter().position(|candidate| *candidate == window)
}

/// Translates `rect` into coordinates relative to `origin`.
///
/// This is the conversion from virtual-screen coordinates into a window's
/// client coordinates, used for thumbnail destinations and clip regions.
#[must_use]
pub fn relative_rect(rect: RECT, origin: (i32, i32)) -> RECT {
  to_local(rect, origin)
}

/// Builds a rect from a top-left origin and a size.
fn world_rect(origin: (i32, i32), size: (i32, i32)) -> RECT {
  RECT {
    left: origin.0,
    top: origin.1,
    right: origin.0.saturating_add(size.0),
    bottom: origin.1.saturating_add(size.1),
  }
}

/// Converts a virtual-screen rect into host-local coordinates.
fn to_local(rect: RECT, origin: (i32, i32)) -> RECT {
  RECT {
    left: rect.left.saturating_sub(origin.0),
    top: rect.top.saturating_sub(origin.1),
    right: rect.right.saturating_sub(origin.0),
    bottom: rect.bottom.saturating_sub(origin.1),
  }
}

/// Host rectangle inside `monitor`.
///
/// With `fullscreen` the whole monitor is used. Otherwise the shared test
/// area is centered inside the monitor, so hosts never exceed the
/// monitored viewport even on a monitor whose origin is not `(0, 0)`.
fn host_rect_for(monitor: RECT, fullscreen: bool) -> anyhow::Result<RECT> {
  let width = monitor.right.saturating_sub(monitor.left);
  let height = monitor.bottom.saturating_sub(monitor.top);

  anyhow::ensure!(
    width > 0 && height > 0,
    "monitor has an empty rect: {width}x{height}"
  );

  if fullscreen {
    return Ok(monitor);
  }

  let area_width = TEST_AREA_WIDTH.min(width);
  let area_height = TEST_AREA_HEIGHT.min(height);
  let left = monitor.left + (width - area_width) / 2;
  let top = monitor.top + (height - area_height) / 2;

  Ok(RECT {
    left,
    top,
    right: left + area_width,
    bottom: top + area_height,
  })
}

/// Fails when the window has a non-client area.
///
/// Thumbnail destinations and window regions are client-relative, so the
/// probe only supports borderless hosts where window and client
/// coordinates coincide.
fn verify_borderless(window: HWND) -> anyhow::Result<()> {
  let mut window_rect = RECT::default();
  let mut client_rect = RECT::default();
  let mut client_origin = windows::Win32::Foundation::POINT::default();

  // SAFETY: Both rects and the point are valid out-pointers for this
  // window.
  unsafe {
    GetWindowRect(window, &raw mut window_rect)?;
    GetClientRect(window, &raw mut client_rect)?;
    let _ = ClientToScreen(window, &raw mut client_origin);
  }

  let window_size = (
    window_rect.right - window_rect.left,
    window_rect.bottom - window_rect.top,
  );
  let client_size = (client_rect.right, client_rect.bottom);

  anyhow::ensure!(
    window_size == client_size,
    "thumbnail host is not borderless: window {window_size:?}, client {client_size:?}"
  );
  anyhow::ensure!(
    (client_origin.x, client_origin.y) == (window_rect.left, window_rect.top),
    "thumbnail host client origin ({}, {}) differs from its window origin ({}, {})",
    client_origin.x,
    client_origin.y,
    window_rect.left,
    window_rect.top
  );

  Ok(())
}

/// Sets the destination of a thumbnail, keeping it visible and opaque.
fn set_thumbnail_properties(
  id: isize,
  destination: RECT,
) -> anyhow::Result<()> {
  let properties = DWM_THUMBNAIL_PROPERTIES {
    dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY,
    rcDestination: destination,
    opacity: 255,
    fVisible: BOOL::from(true),
    ..Default::default()
  };

  // SAFETY: `properties` is fully initialized and outlives the call, and
  // the thumbnail ID was returned by DWM.
  unsafe { DwmUpdateThumbnailProperties(id, &raw const properties) }
    .map_err(|err| anyhow::anyhow!("DwmUpdateThumbnailProperties: {err}"))
}

/// Unregisters every thumbnail ID, returning the first error.
///
/// The list is emptied even when DWM rejects an ID (e.g. because its
/// source window was destroyed and DWM already dropped the thumbnail).
fn unregister_thumbnails(ids: &mut Vec<isize>) -> Option<anyhow::Error> {
  let mut first_error = None;

  for id in std::mem::take(ids) {
    // SAFETY: Each ID was returned by `DwmRegisterThumbnail` and is
    // released exactly once.
    if let Err(err) = unsafe { DwmUnregisterThumbnail(id) } {
      first_error.get_or_insert_with(|| {
        anyhow::anyhow!("DwmUnregisterThumbnail({id}): {err}")
      });
    }
  }

  first_error
}

/// Registers the host window class once per process.
fn register_host_class() -> anyhow::Result<()> {
  if HOST_CLASS_REGISTERED.load(Ordering::Acquire) {
    return Ok(());
  }

  // SAFETY: The class is registered with the module instance of this
  // process and the window procedure has the required signature.
  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| anyhow::anyhow!("GetModuleHandleW: {err}"))?;
    let class = WNDCLASSW {
      lpszClassName: HOST_CLASS_NAME,
      lpfnWndProc: Some(host_proc),
      hInstance: instance.into(),
      ..Default::default()
    };
    if RegisterClassW(&raw const class) == 0 {
      return Err(anyhow::anyhow!(
        "RegisterClassW(thumbnail host) failed: {}",
        windows::core::Error::from_win32()
      ));
    }
  }

  HOST_CLASS_REGISTERED.store(true, Ordering::Release);
  Ok(())
}

/// Window procedure of a thumbnail host.
///
/// The host paints nothing and is transparent to hit tests, so clicks
/// during a slide reach the windows below it.
unsafe extern "system" fn host_proc(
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
    WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
    _ => DefWindowProcW(window, message, wparam, lparam),
  }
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
  fn fullscreen_host_is_the_monitor() {
    let monitor = rect(-1920, -100, 0, 1100);

    assert_eq!(host_rect_for(monitor, true).unwrap(), monitor);
  }

  #[test]
  fn windowed_host_is_centered_inside_a_negative_monitor() {
    let monitor = rect(-1920, -100, 0, 1100);
    let host = host_rect_for(monitor, false).unwrap();

    assert!(host.left >= monitor.left);
    assert!(host.top >= monitor.top);
    assert!(host.right <= monitor.right);
    assert!(host.bottom <= monitor.bottom);
    assert_eq!(host.right - host.left, TEST_AREA_WIDTH.min(1920));
    assert_eq!(host.bottom - host.top, TEST_AREA_HEIGHT.min(1200));

    // Centered: equal margins on both sides.
    assert_eq!(host.left - monitor.left, monitor.right - host.right);
    assert_eq!(host.top - monitor.top, monitor.bottom - host.bottom);
  }

  #[test]
  fn windowed_host_shrinks_to_a_small_monitor() {
    let monitor = rect(0, 0, 800, 600);
    let host = host_rect_for(monitor, false).unwrap();

    assert_eq!(host, monitor);
  }

  #[test]
  fn empty_monitor_is_rejected() {
    assert!(host_rect_for(rect(10, 10, 10, 100), false).is_err());
    assert!(host_rect_for(rect(0, 0, 100, 0), true).is_err());
  }

  #[test]
  fn world_rect_keeps_size_while_moving() {
    let start = world_rect((-1920, 0), (1280, 720));
    let moved = world_rect((-1920 - 500, 0), (1280, 720));

    assert_eq!(start.right - start.left, 1280);
    assert_eq!(moved.right - moved.left, 1280);
    assert_eq!(moved.left, start.left - 500);
    assert_eq!(moved.right, start.right - 500);
  }

  #[test]
  fn world_rect_saturates_instead_of_overflowing() {
    let host = world_rect((i32::MAX - 10, i32::MIN + 10), (100, 100));

    assert_eq!(host.right, i32::MAX);
    assert_eq!(host.bottom, i32::MIN + 110);
  }

  #[test]
  fn to_local_subtracts_negative_origins() {
    let source = rect(-1800, 50, -1500, 350);

    assert_eq!(to_local(source, (-1920, 0)), rect(120, 50, 420, 350));
  }

  #[test]
  fn to_local_is_the_inverse_of_the_origin() {
    let source = rect(100, 200, 500, 600);
    let origin = (-250, -50);

    let local = to_local(source, origin);

    assert_eq!(local.left + origin.0, source.left);
    assert_eq!(local.top + origin.1, source.top);
    assert_eq!(local.right + origin.0, source.right);
    assert_eq!(local.bottom + origin.1, source.bottom);
  }

  #[test]
  fn z_rank_orders_topmost_first() {
    let order = [HWND(10), HWND(20), HWND(30)];

    assert_eq!(z_rank(&order, HWND(10)), Some(0));
    assert_eq!(z_rank(&order, HWND(30)), Some(2));
    assert_eq!(z_rank(&order, HWND(40)), None);
  }

  #[test]
  fn pump_outcome_defaults_to_no_traffic() {
    let outcome = PumpOutcome::default();

    assert_eq!(outcome.messages, 0);
    assert!(!outcome.cancel);
  }
}
