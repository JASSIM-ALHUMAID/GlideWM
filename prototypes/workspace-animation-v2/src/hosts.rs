//! Top-level thumbnail host windows for scenario B.
//!
//! FILL by the B agent. A host is one click-through, non-activating
//! overlay window (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE |
//! WS_EX_TOOLWINDOW`) that owns a set of DWM thumbnails of foreign fixture
//! windows. All methods must run on the thread that created the host, and
//! [`ThumbnailHost::destroy`] must be called there too.

use windows::Win32::Foundation::{HWND, RECT};

/// One overlay window hosting the thumbnails of a workspace.
///
/// FILL by the B agent: the stub carries no state yet.
#[derive(Debug)]
pub struct ThumbnailHost {
  _private: (),
}

impl ThumbnailHost {
  /// Creates a host confined to `monitor` (or to the whole monitor when
  /// `fullscreen` is set).
  ///
  /// FILL by the B agent.
  ///
  /// # Errors
  ///
  /// The stub always fails.
  pub fn create(
    _monitor: RECT,
    _fullscreen: bool,
  ) -> anyhow::Result<Self> {
    anyhow::bail!("hosts::ThumbnailHost::create is not implemented yet (FILL by B agent)")
  }

  /// Registers the thumbnail of `source`, drawn at `destination`
  /// (host-relative).
  ///
  /// FILL by the B agent.
  ///
  /// # Errors
  ///
  /// The stub always fails.
  pub fn register(
    &mut self,
    _source: HWND,
    _destination: RECT,
  ) -> anyhow::Result<()> {
    anyhow::bail!("hosts::ThumbnailHost::register is not implemented yet (FILL by B agent)")
  }

  /// Moves the host to `(origin_x, origin_y)` in virtual-screen
  /// coordinates.
  ///
  /// FILL by the B agent: a batched move (`BeginDeferWindowPos` /
  /// `EndDeferWindowPos`) is expected so both hosts move in one pass.
  ///
  /// # Errors
  ///
  /// The stub always fails.
  pub fn move_batch(
    &mut self,
    _origin_x: i32,
    _origin_y: i32,
  ) -> anyhow::Result<()> {
    anyhow::bail!("hosts::ThumbnailHost::move_batch is not implemented yet (FILL by B agent)")
  }

  /// Clips the host content to `region` (host-local), or removes the
  /// region when `None`.
  ///
  /// FILL by the B agent.
  ///
  /// # Errors
  ///
  /// The stub always fails.
  pub fn set_clip(&mut self, _region: Option<RECT>) -> anyhow::Result<()> {
    anyhow::bail!("hosts::ThumbnailHost::set_clip is not implemented yet (FILL by B agent)")
  }

  /// Destroys the host window on its owner thread.
  ///
  /// FILL by the B agent.
  ///
  /// # Errors
  ///
  /// The stub always fails.
  pub fn destroy(self) -> anyhow::Result<()> {
    anyhow::bail!("hosts::ThumbnailHost::destroy is not implemented yet (FILL by B agent)")
  }
}
