//! Thin wrapper over the DirectComposition device, target and visuals.

use windows::{
  core::{IUnknown, Result},
  Win32::{
    Foundation::{HWND, BOOL},
    Graphics::DirectComposition::{
      DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget,
      IDCompositionVisual,
    },
  },
};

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
  pub fn new(window: HWND) -> Result<Self> {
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
  pub fn surface_from_hwnd(&self, window: HWND) -> Result<IUnknown> {
    // SAFETY: `window` is a handle supplied by the caller; the API
    // validates it and returns an error for invalid handles.
    unsafe { self.device.CreateSurfaceFromHwnd(window) }
  }

  /// Creates an empty visual.
  pub fn visual(&self) -> Result<IDCompositionVisual> {
    // SAFETY: The device is live.
    unsafe { self.device.CreateVisual() }
  }

  /// Makes `child` a child of `parent`, above `above` when given.
  pub fn add_child(
    &self,
    parent: &IDCompositionVisual,
    child: &IDCompositionVisual,
    above: Option<&IDCompositionVisual>,
  ) -> Result<()> {
    // SAFETY: All visuals belong to this device.
    unsafe { parent.AddVisual(child, BOOL::from(false), above) }
  }

  /// Sets the content of a visual.
  pub fn set_content(
    &self,
    visual: &IDCompositionVisual,
    surface: &IUnknown,
  ) -> Result<()> {
    // SAFETY: The surface belongs to this device.
    unsafe { visual.SetContent(surface) }
  }

  /// Clears the content of a visual.
  pub fn clear_content(&self, visual: &IDCompositionVisual) -> Result<()> {
    // SAFETY: The visual belongs to this device.
    unsafe { visual.SetContent(None) }
  }

  /// Moves a visual to the given offset.
  pub fn set_offset(
    &self,
    visual: &IDCompositionVisual,
    x: f32,
    y: f32,
  ) -> Result<()> {
    // SAFETY: The visual belongs to this device.
    unsafe {
      visual.SetOffsetX2(x)?;
      visual.SetOffsetY2(y)
    }
  }

  /// Submits all pending changes as one batch.
  pub fn commit(&self) -> Result<()> {
    // SAFETY: The device is live.
    unsafe { self.device.Commit() }
  }

  /// Removes every visual from the root and commits.
  pub fn remove_all(&self) -> Result<()> {
    // SAFETY: The root belongs to this device.
    unsafe {
      self.root.RemoveAllVisuals()?;
      self.device.Commit()
    }
  }

  /// Detaches all visuals from the overlay.
  pub fn clear(&self) -> Result<()> {
    // SAFETY: The target and root belong to this device.
    unsafe {
      self.target.SetRoot(None)?;
      self.device.Commit()
    }
  }
}
