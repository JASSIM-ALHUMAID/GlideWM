//! Desktop Duplication capture session for scenario C1.
//!
//! FILL by the C1 agent. The planned shape is one owner thread (or a
//! serialized render thread) with:
//!
//! - `open(output_index)`: create the D3D11 device for the adapter that
//!   owns the output and call `DuplicateOutput`.
//! - `acquire(timeout)`: bounded `AcquireNextFrame`; a timeout is a normal
//!   result (static desktop), not an error.
//! - `copy(rect)`: GPU copy of the validated area into a private resource
//!   while the frame is valid.
//! - `release()`: release every successful acquisition exactly once (scope
//!   guard on error paths).
//! - `close()`: drop the duplication and the device.
//!
//! Frames carry a switch ID and a generation so late frames can be
//! rejected.

/// Placeholder for the capture session types.
///
/// FILL by the C1 agent.
#[derive(Debug)]
pub struct DesktopDuplication {
  _private: (),
}

impl DesktopDuplication {
  /// Opens a duplication session on the given DXGI output.
  ///
  /// FILL by the C1 agent.
  ///
  /// # Errors
  ///
  /// The stub always fails.
  pub fn open(_output_index: u32) -> anyhow::Result<Self> {
    anyhow::bail!(
      "capture_duplication::DesktopDuplication::open is not implemented yet (FILL by C1 agent)"
    )
  }
}
