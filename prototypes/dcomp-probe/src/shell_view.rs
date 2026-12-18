//! The shell application-view cloak, mirroring GlideWM's production path.
//!
//! GlideWM cloaks windows through the undocumented
//! `IApplicationView::SetCloak` shell interface. The probe reproduces the
//! same interface definitions so that a child-window result can never be
//! mistaken for a production-path result.

use std::mem::size_of;

use windows::{
  core::{ComInterface, IUnknown, IUnknown_Vtbl, GUID, HRESULT},
  Win32::{
    Foundation::HWND,
    Graphics::Dwm::{
      DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAK,
      DWMWA_CLOAKED,
    },
    System::Com::{
      CoCreateInstance, CoInitializeEx, IServiceProvider,
      CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    },
  },
};

/// COM class identifier (CLSID) for the Windows Shell `IServiceProvider`.
const CLSID_IMMERSIVE_SHELL: GUID =
  GUID::from_u128(0xC2F03A33_21F5_47FA_B4BB_156362A2F239);

/// Handle to the shell's application-view collection.
pub struct ShellViews {
  collection: IApplicationViewCollection,
}

impl ShellViews {
  /// Connects to the shell's application-view collection.
  ///
  /// COM is initialized for the calling thread for the lifetime of the
  /// process; the probe is short-lived, so it never uninitializes.
  pub fn new() -> Result<Self, String> {
    // SAFETY: COM is initialized for this thread; a second initialization
    // with the same apartment model succeeds.
    unsafe {
      let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

      let provider: IServiceProvider =
        CoCreateInstance(&CLSID_IMMERSIVE_SHELL, None, CLSCTX_ALL)
          .map_err(|err| format!("CoCreateInstance(ImmersiveShell): {err}"))?;

      let collection = provider
        .QueryService(&IApplicationViewCollection::IID)
        .map_err(|err| format!("QueryService(IApplicationViewCollection): {err}"))?;

      Ok(Self { collection })
    }
  }

  /// Applies or clears the shell cloak of a window.
  ///
  /// This is the same `SetCloak(1, 2)` call GlideWM uses to hide windows
  /// during animations.
  pub fn set_cloak(
    &self,
    window: HWND,
    cloaked: bool,
  ) -> Result<(), String> {
    let view = self.view_of(window)?;

    // SAFETY: `view` is a live shell interface.
    unsafe {
      view
        .set_cloak(1, if cloaked { 2 } else { 0 })
        .ok()
        .map_err(|err| format!("SetCloak: {err}"))
    }
  }

  /// Whether the shell knows an application view for a window.
  pub fn has_view(&self, window: HWND) -> Result<bool, String> {
    self.view_of(window).map(|_| true)
  }

  /// Looks up the shell application view of a window.
  fn view_of(&self, window: HWND) -> Result<IApplicationView, String> {
    // SAFETY: `collection` is a live shell interface; `view` receives the
    // out-pointer and is checked before use.
    unsafe {
      let mut view: Option<IApplicationView> = None;

      self
        .collection
        .get_view_for_hwnd(window.0, &raw mut view)
        .ok()
        .map_err(|err| format!("GetViewForHwnd: {err}"))?;

      view.ok_or_else(|| "no application view for window".to_string())
    }
  }
}

/// Reads the DWM cloaked attribute of a window.
///
/// Returns the raw `DWMWA_CLOAKED` flags, or `None` when the query fails.
#[must_use]
pub fn dwm_cloaked_flags(window: HWND) -> Option<u32> {
  let mut flags: u32 = 0;

  // SAFETY: `flags` is a valid `u32` buffer of the announced size.
  let result = unsafe {
    DwmGetWindowAttribute(
      window,
      DWMWA_CLOAKED,
      (&raw mut flags).cast(),
      size_of::<u32>() as u32,
    )
  };

  result.is_ok().then_some(flags)
}

/// Whether DWM currently reports the window as cloaked.
#[must_use]
pub fn is_dwm_cloaked(window: HWND) -> bool {
  dwm_cloaked_flags(window).is_some_and(|flags| flags != 0)
}

/// Applies or clears the DWM cloak (`DWMWA_CLOAK`) of a window.
///
/// Microsoft recommends this cloak when a layered window must be hidden
/// while its content stays composed into a DirectComposition surface.
pub fn set_dwm_cloak(window: HWND, cloaked: bool) -> Result<(), String> {
  let value: i32 = i32::from(cloaked);

  // SAFETY: `value` is a valid `i32` buffer of the announced size.
  let result = unsafe {
    DwmSetWindowAttribute(
      window,
      DWMWA_CLOAK,
      (&raw const value).cast(),
      size_of::<i32>() as u32,
    )
  };

  result
    .map_err(|err| format!("DwmSetWindowAttribute(DWMWA_CLOAK): {err}"))
}

/// Undocumented COM interface for the shell's application views.
///
/// Filler methods match the vtable layout of the real interface.
#[windows_interface::interface("1841c6d7-4f9d-42c0-af41-8747538f10e5")]
pub unsafe trait IApplicationViewCollection: IUnknown {
  pub unsafe fn m1(&self);
  pub unsafe fn m2(&self);
  pub unsafe fn m3(&self);
  pub unsafe fn get_view_for_hwnd(
    &self,
    window: isize,
    application_view: *mut Option<IApplicationView>,
  ) -> HRESULT;
}

/// Undocumented COM interface for one shell application view.
///
/// Filler methods match the vtable layout of the real interface.
#[windows_interface::interface("372E1D3B-38D3-42E4-A15B-8AB2B178F513")]
pub unsafe trait IApplicationView: IUnknown {
  pub unsafe fn m1(&self);
  pub unsafe fn m2(&self);
  pub unsafe fn m3(&self);
  pub unsafe fn m4(&self);
  pub unsafe fn m5(&self);
  pub unsafe fn m6(&self);
  pub unsafe fn m7(&self);
  pub unsafe fn m8(&self);
  pub unsafe fn m9(&self);
  pub unsafe fn set_cloak(
    &self,
    cloak_type: u32,
    cloak_flag: i32,
  ) -> HRESULT;
}
