//! Probe-owned overlay host, DirectComposition wrapper and message pump.
//!
//! The overlay is a topmost, layered, click-through tool window that never
//! activates. Its visual tree is owned by [`Composition`]; the window and
//! all COM objects are created and destroyed on the thread that calls
//! [`Overlay::create`].
//!
//! [`pump_messages`] also implements the emergency cancel key (ESC): every
//! scenario pump loop must stop cleanly when it returns `true`.

use std::{
  sync::atomic::{AtomicBool, Ordering},
  thread,
  time::{Duration, Instant},
};

use windows::{
  core::{w, IUnknown, Result as WinResult, PCWSTR},
  Win32::{
    Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::{
      DirectComposition::{
        DCompositionCreateDevice, IDCompositionDevice,
        IDCompositionTarget, IDCompositionVisual,
      },
      Gdi::{BeginPaint, EndPaint, PAINTSTRUCT},
    },
    System::{
      Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
      LibraryLoader::GetModuleHandleW,
    },
    UI::{
      Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE},
      WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        PeekMessageW, RegisterClassW, SetLayeredWindowAttributes,
        ShowWindow, TranslateMessage, HTTRANSPARENT, LWA_ALPHA, MSG,
        PM_REMOVE, SW_SHOWNOACTIVATE, WM_ERASEBKGND, WM_NCHITTEST,
        WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
      },
    },
  },
};

/// Window class of the probe-owned DirectComposition overlay.
pub const OVERLAY_CLASS: PCWSTR = w!("GlideWMProbeV2Overlay");

/// Whether the overlay window class has been registered in this process.
static OVERLAY_REGISTERED: AtomicBool = AtomicBool::new(false);

/// COM apartment guard for the UI thread.
///
/// Initializes a single-threaded apartment on construction and
/// uninitializes it on drop, on the same thread.
pub struct ComApartment {
  _private: (),
}

impl ComApartment {
  /// Initializes the COM apartment of the calling thread.
  ///
  /// # Errors
  ///
  /// Returns an error when COM cannot be initialized.
  pub fn new() -> anyhow::Result<Self> {
    // SAFETY: The successful initialization is balanced by
    // `CoUninitialize` in `Drop`, on the same thread.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
      .map_err(|err| anyhow::anyhow!("CoInitializeEx: {err}"))?;
    Ok(Self { _private: () })
  }
}

impl Drop for ComApartment {
  fn drop(&mut self) {
    // SAFETY: Matches the successful `CoInitializeEx` in
    // `ComApartment::new`.
    unsafe { CoUninitialize() };
  }
}

/// A DirectComposition device bound to one overlay window.
pub struct Composition {
  window: HWND,
  device: IDCompositionDevice,
  target: IDCompositionTarget,
  root: IDCompositionVisual,
}

impl Composition {
  /// Creates a composition device and binds it to `window`.
  ///
  /// The target is attached to the top of the window's visual tree.
  ///
  /// # Errors
  ///
  /// Returns an error when the device, target or root visual cannot be
  /// created.
  pub fn new(window: HWND) -> WinResult<Self> {
    // SAFETY: Creating a device without a DXGI device is supported; the
    // returned COM interfaces are kept alive by the struct.
    unsafe {
      let device: IDCompositionDevice = DCompositionCreateDevice(None)?;
      let target = device.CreateTargetForHwnd(window, BOOL::from(true))?;
      let root = device.CreateVisual()?;
      target.SetRoot(&root)?;
      device.Commit()?;

      Ok(Self {
        window,
        device,
        target,
        root,
      })
    }
  }

  /// The overlay window this composition is bound to.
  #[must_use]
  pub fn window(&self) -> HWND {
    self.window
  }

  /// The root visual of the overlay.
  #[must_use]
  pub fn root(&self) -> &IDCompositionVisual {
    &self.root
  }

  /// Creates a surface that wraps the content of `window`.
  ///
  /// The returned interface is an `IDCompositionSurface` at runtime; the
  /// binding exposes it as `IUnknown`.
  ///
  /// # Errors
  ///
  /// Returns an error when the window cannot be wrapped (foreign windows
  /// are rejected by the API).
  pub fn surface_from_hwnd(&self, window: HWND) -> WinResult<IUnknown> {
    // SAFETY: `window` is a handle supplied by the caller; the API
    // validates it and returns an error for invalid handles.
    unsafe { self.device.CreateSurfaceFromHwnd(window) }
  }

  /// Creates an empty visual.
  ///
  /// # Errors
  ///
  /// Returns an error when the device cannot create a visual.
  pub fn visual(&self) -> WinResult<IDCompositionVisual> {
    // SAFETY: The device is live.
    unsafe { self.device.CreateVisual() }
  }

  /// Makes `child` a child of `parent`, above `above` when given.
  ///
  /// # Errors
  ///
  /// Returns an error when the visuals do not belong to this device.
  pub fn add_child(
    &self,
    parent: &IDCompositionVisual,
    child: &IDCompositionVisual,
    above: Option<&IDCompositionVisual>,
  ) -> WinResult<()> {
    // SAFETY: All visuals belong to this device.
    unsafe { parent.AddVisual(child, BOOL::from(false), above) }
  }

  /// Sets the content of a visual.
  ///
  /// # Errors
  ///
  /// Returns an error when the surface does not belong to this device.
  pub fn set_content(
    &self,
    visual: &IDCompositionVisual,
    surface: &IUnknown,
  ) -> WinResult<()> {
    // SAFETY: The surface belongs to this device.
    unsafe { visual.SetContent(surface) }
  }

  /// Clears the content of a visual.
  ///
  /// # Errors
  ///
  /// Returns an error when the visual does not belong to this device.
  pub fn clear_content(
    &self,
    visual: &IDCompositionVisual,
  ) -> WinResult<()> {
    // SAFETY: The visual belongs to this device.
    unsafe { visual.SetContent(None) }
  }

  /// Moves a visual to the given offset.
  ///
  /// # Errors
  ///
  /// Returns an error when the visual does not belong to this device.
  pub fn set_offset(
    &self,
    visual: &IDCompositionVisual,
    x: f32,
    y: f32,
  ) -> WinResult<()> {
    // SAFETY: The visual belongs to this device.
    unsafe {
      visual.SetOffsetX2(x)?;
      visual.SetOffsetY2(y)
    }
  }

  /// Submits all pending changes as one batch.
  ///
  /// # Errors
  ///
  /// Returns an error when the device cannot commit.
  pub fn commit(&self) -> WinResult<()> {
    // SAFETY: The device is live.
    unsafe { self.device.Commit() }
  }

  /// Removes every visual from the root and commits.
  ///
  /// # Errors
  ///
  /// Returns an error when the device cannot update the visual tree.
  pub fn remove_all(&self) -> WinResult<()> {
    // SAFETY: The root belongs to this device.
    unsafe {
      self.root.RemoveAllVisuals()?;
      self.device.Commit()
    }
  }

  /// Detaches all visuals from the overlay.
  ///
  /// # Errors
  ///
  /// Returns an error when the target cannot be updated.
  pub fn clear(&self) -> WinResult<()> {
    // SAFETY: The target and root belong to this device.
    unsafe {
      self.target.SetRoot(None)?;
      self.device.Commit()
    }
  }
}

/// A transparent, click-through overlay window with a DirectComposition
/// tree.
///
/// The window is created at `rect` (which the caller limits to the fixed
/// test area unless full-screen mode was requested) with
/// `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE |
/// WS_EX_TOOLWINDOW`, so it can never take focus or intercept input.
pub struct Overlay {
  window: HWND,
  composition: Composition,
}

impl Overlay {
  /// Creates the overlay window and its composition tree.
  ///
  /// # Errors
  ///
  /// Returns an error when the window class cannot be registered, the
  /// window cannot be created or DirectComposition cannot be initialized.
  pub fn create(rect: RECT) -> anyhow::Result<Self> {
    register_overlay_class()?;

    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    anyhow::ensure!(
      width > 0 && height > 0,
      "overlay has an empty rect: {width}x{height}"
    );

    // SAFETY: The module instance belongs to this process, the class was
    // registered above and every handle stays on this thread.
    unsafe {
      let instance = GetModuleHandleW(None)
        .map_err(|err| anyhow::anyhow!("GetModuleHandleW: {err}"))?;

      let window = CreateWindowExW(
        WS_EX_LAYERED
          | WS_EX_TRANSPARENT
          | WS_EX_NOACTIVATE
          | WS_EX_TOOLWINDOW
          | WS_EX_TOPMOST
          | WS_EX_NOREDIRECTIONBITMAP,
        OVERLAY_CLASS,
        w!("wa2-overlay"),
        WS_POPUP | WS_VISIBLE,
        rect.left,
        rect.top,
        width,
        height,
        None,
        None,
        instance,
        None,
      );

      if window.0 == 0 {
        return Err(anyhow::anyhow!(
          "CreateWindowExW(overlay) failed: {}",
          windows::core::Error::from_win32()
        ));
      }

      // Keep the layered window fully opaque; transparency comes from the
      // DirectComposition visual tree.
      let _ =
        SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA);
      let _ = ShowWindow(window, SW_SHOWNOACTIVATE);

      match Composition::new(window) {
        Ok(composition) => Ok(Self {
          window,
          composition,
        }),
        Err(err) => {
          let _ = DestroyWindow(window);
          Err(anyhow::anyhow!("initialize DirectComposition: {err}"))
        }
      }
    }
  }

  /// The overlay window handle.
  #[must_use]
  pub fn window(&self) -> HWND {
    self.window
  }

  /// The composition tree bound to the overlay.
  #[must_use]
  pub fn composition(&self) -> &Composition {
    &self.composition
  }
}

impl Drop for Overlay {
  /// Destroys the overlay on its owner thread.
  ///
  /// Teardown errors are logged but cannot fail a `Drop`.
  fn drop(&mut self) {
    if let Err(err) = self.composition.clear() {
      eprintln!("wa2: clear overlay composition: {err}");
    }

    // SAFETY: The window was created on this thread and is destroyed once.
    if let Err(err) = unsafe { DestroyWindow(self.window) } {
      eprintln!("wa2: destroy overlay window: {err}");
    }
  }
}

/// Pumps all pending window messages without blocking.
///
/// Returns `true` when the emergency cancel key (ESC) is down. Scenarios
/// must poll this in their pump loops and stop cleanly when it returns
/// `true`.
pub fn pump_messages() -> bool {
  let mut message = MSG::default();

  // SAFETY: `message` is a valid writable `MSG`; `PeekMessageW` does not
  // block and `DispatchMessageW` receives only messages it filled in.
  unsafe {
    while PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE).as_bool() {
      let _ = TranslateMessage(&raw const message);
      DispatchMessageW(&raw const message);
    }
  }

  cancel_requested()
}

/// Whether the emergency cancel key (ESC) is currently held down.
#[must_use]
pub fn cancel_requested() -> bool {
  // SAFETY: `GetAsyncKeyState` has no preconditions. The high bit of the
  // result reports whether the key is down.
  unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE.0)) < 0 }
}

/// Pumps messages until `duration` elapsed.
///
/// Returns `true` when the emergency cancel key was pressed, in which case
/// the caller should abort.
pub fn pump_for(duration: Duration) -> bool {
  let deadline = Instant::now() + duration;

  loop {
    if pump_messages() {
      return true;
    }

    if Instant::now() >= deadline {
      return false;
    }

    thread::sleep(Duration::from_millis(2));
  }
}

/// Registers the overlay window class once per process.
fn register_overlay_class() -> anyhow::Result<()> {
  if OVERLAY_REGISTERED.load(Ordering::Acquire) {
    return Ok(());
  }

  // SAFETY: The class is registered with the module instance of this
  // process and the window procedure has the required signature.
  unsafe {
    let instance = GetModuleHandleW(None)
      .map_err(|err| anyhow::anyhow!("GetModuleHandleW: {err}"))?;
    let class = WNDCLASSW {
      lpszClassName: OVERLAY_CLASS,
      lpfnWndProc: Some(overlay_proc),
      hInstance: instance.into(),
      ..Default::default()
    };
    if RegisterClassW(&raw const class) == 0 {
      return Err(anyhow::anyhow!(
        "RegisterClassW(overlay) failed: {}",
        windows::core::Error::from_win32()
      ));
    }
  }

  OVERLAY_REGISTERED.store(true, Ordering::Release);
  Ok(())
}

/// Window procedure of the overlay.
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
