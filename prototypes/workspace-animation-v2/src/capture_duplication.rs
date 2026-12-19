//! Desktop Duplication capture session for scenario C1.
//!
//! One [`DesktopDuplication`] owns the D3D11 device of the adapter that
//! owns an output, its immediate context and the
//! `IDXGIOutputDuplication` of that output. Every method must run on the
//! thread that opened the session: the session checks this at runtime
//! instead of sharing the immediate context between threads.
//!
//! The lifecycle mirrors the C1 requirements of the V2 plan:
//!
//! - [`DesktopDuplication::open`] creates the device on the adapter that
//!   owns the requested output and calls `DuplicateOutput`.
//! - [`DesktopDuplication::acquire`] performs one bounded
//!   `AcquireNextFrame`. A timeout is a normal result on a static desktop
//!   ([`Acquisition::Timeout`]), and pointer-only frames are rejected
//!   ([`Acquisition::Skipped`]) because they carry no desktop image
//!   update.
//! - The returned [`AcquiredFrame`] is a scope guard: it releases the
//!   frame exactly once, on drop, after ordering the queued GPU work. The
//!   borrowed desktop texture is dropped before `ReleaseFrame` and is
//!   never kept afterwards.
//! - [`AcquiredFrame::copy`] copies a validated rectangle on the GPU into
//!   a private texture that is independent of the borrowed desktop
//!   resource.
//! - Access loss, device removal and session changes are typed
//!   [`CaptureError`]s. The session drops the duplication and the device
//!   when they happen (a locked or secure desktop surfaces as access loss)
//!   and rebuilds lazily on the next acquisition.
//!
//! Frames are stamped with a [`SwitchTag`] (switch ID and session
//! generation) so a frame from an obsolete switch is rejected instead of
//! being presented.

use std::{
  fmt,
  thread::{self, ThreadId},
  time::{Duration, Instant},
};

use windows::{
  core::{ComInterface, HRESULT},
  Win32::{
    Foundation::{E_ACCESSDENIED, HMODULE, POINT, RECT},
    Graphics::{
      Direct3D::{
        D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
      },
      Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
        ID3D11Texture2D, D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
      },
      Dxgi::{
        Common::{
          DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION,
          DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE180,
          DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
          DXGI_SAMPLE_DESC,
        },
        CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput,
        IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
        DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED,
        DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
        DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED,
        DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_DESC, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTPUT_DESC,
      },
      Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY},
    },
  },
};

use crate::metrics::Qpc;

/// Minimum time between two lazy rebuild attempts.
///
/// A failed rebuild (for example while the desktop is locked) is cached
/// for this long so callers cannot turn a retry loop into a tight loop.
const REBUILD_BACKOFF: Duration = Duration::from_millis(500);

/// Error of the capture module.
///
/// DXGI failures are mapped to the typed variants the C1 scenario has to
/// react to; everything else keeps the stage and the `HRESULT`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
  /// A method ran on a thread other than the owner of the session.
  WrongThread {
    /// Thread that opened the session.
    owner: ThreadId,
    /// Thread that called the method.
    caller: ThreadId,
  },
  /// The session was closed and cannot be used again.
  Closed,
  /// The caller's switch tag does not match the session generation.
  StaleTag {
    /// Tag the caller expected to be current.
    expected: SwitchTag,
    /// Tag of the current session.
    actual: SwitchTag,
  },
  /// The requested copy rectangle does not intersect the surface.
  InvalidRect {
    /// Requested rectangle, in surface coordinates.
    rect: RECT,
    /// Width of the surface.
    width: u32,
    /// Height of the surface.
    height: u32,
  },
  /// The duplication became invalid (desktop switch, mode change, lock,
  /// secure desktop or full-screen application).
  AccessLost,
  /// The D3D11 device was removed or reset.
  DeviceRemoved,
  /// The session was disconnected or the desktop changed owner.
  SessionChanged,
  /// The secure desktop (lock screen, UAC) does not allow capture.
  SecureDesktop,
  /// The output or its metadata cannot be captured or presented.
  UnsupportedMode,
  /// Too many applications already duplicate this output.
  CaptureLimit,
  /// Another DXGI failure, with the stage that produced it.
  Dxgi {
    /// Operation that failed.
    stage: &'static str,
    /// Failure code.
    code: HRESULT,
  },
  /// A D3D11 failure, with the stage that produced it.
  D3d {
    /// Operation that failed.
    stage: &'static str,
    /// Failure code.
    code: HRESULT,
  },
  /// A non-COM failure, with the stage that produced it.
  Win32 {
    /// Operation that failed.
    stage: &'static str,
    /// Human-readable detail.
    message: String,
  },
}

impl CaptureError {
  /// Maps a DXGI error to the typed variants of the module.
  fn from_dxgi(stage: &'static str, error: windows::core::Error) -> Self {
    let code = error.code();

    match classify_acquire(code) {
      AcquireClass::AccessLost => Self::AccessLost,
      AcquireClass::DeviceRemoved => Self::DeviceRemoved,
      AcquireClass::SessionChanged => Self::SessionChanged,
      AcquireClass::Frame
      | AcquireClass::Timeout
      | AcquireClass::Failed => {
        if code == E_ACCESSDENIED {
          Self::SecureDesktop
        } else if code == DXGI_ERROR_UNSUPPORTED {
          Self::UnsupportedMode
        } else if code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE {
          Self::CaptureLimit
        } else {
          Self::Dxgi { stage, code }
        }
      }
    }
  }

  /// Maps a D3D11 error to the typed variants of the module.
  fn from_d3d(stage: &'static str, error: windows::core::Error) -> Self {
    match classify_acquire(error.code()) {
      AcquireClass::DeviceRemoved => Self::DeviceRemoved,
      _ => Self::D3d {
        stage,
        code: error.code(),
      },
    }
  }

  /// Whether the session has to be dropped after this error.
  const fn invalidates_session(&self) -> bool {
    matches!(
      self,
      Self::AccessLost
        | Self::DeviceRemoved
        | Self::SessionChanged
        | Self::SecureDesktop
    )
  }

  /// Short machine-readable name used in reports.
  #[must_use]
  pub const fn as_str(&self) -> &'static str {
    match self {
      Self::WrongThread { .. } => "wrong_thread",
      Self::Closed => "closed",
      Self::StaleTag { .. } => "stale_tag",
      Self::InvalidRect { .. } => "invalid_rect",
      Self::AccessLost => "access_lost",
      Self::DeviceRemoved => "device_removed",
      Self::SessionChanged => "session_changed",
      Self::SecureDesktop => "secure_desktop",
      Self::UnsupportedMode => "unsupported_mode",
      Self::CaptureLimit => "capture_limit",
      Self::Dxgi { .. } => "dxgi_error",
      Self::D3d { .. } => "d3d_error",
      Self::Win32 { .. } => "win32_error",
    }
  }
}

impl fmt::Display for CaptureError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::WrongThread { owner, caller } => write!(
        formatter,
        "capture session owned by {owner:?} was used from {caller:?}"
      ),
      Self::Closed => write!(formatter, "capture session is closed"),
      Self::StaleTag { expected, actual } => write!(
        formatter,
        "stale switch tag {actual:?} (current {expected:?})"
      ),
      Self::InvalidRect {
        rect,
        width,
        height,
      } => write!(
        formatter,
        "rect ({}, {})-({}, {}) does not intersect the {width}x{height} \
         surface",
        rect.left, rect.top, rect.right, rect.bottom
      ),
      Self::AccessLost => write!(
        formatter,
        "duplication access lost (desktop switch, mode change, lock or \
         secure desktop)"
      ),
      Self::DeviceRemoved => {
        write!(formatter, "D3D11 device removed or reset")
      }
      Self::SessionChanged => write!(formatter, "session disconnected"),
      Self::SecureDesktop => {
        write!(formatter, "the secure desktop denies capture")
      }
      Self::UnsupportedMode => write!(
        formatter,
        "the output or its metadata cannot be captured or presented"
      ),
      Self::CaptureLimit => write!(
        formatter,
        "too many applications already duplicate this output"
      ),
      Self::Dxgi { stage, code } => {
        write!(formatter, "{stage} failed with DXGI error {code:?}")
      }
      Self::D3d { stage, code } => {
        write!(formatter, "{stage} failed with D3D11 error {code:?}")
      }
      Self::Win32 { stage, message } => {
        write!(formatter, "{stage}: {message}")
      }
    }
  }
}

impl std::error::Error for CaptureError {}

/// How one `AcquireNextFrame` (or `DuplicateOutput`) `HRESULT` is handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcquireClass {
  /// A desktop frame is available.
  Frame,
  /// The timeout elapsed before a frame arrived; normal on a static
  /// desktop.
  Timeout,
  /// The duplication is no longer valid and must be rebuilt.
  AccessLost,
  /// The device was removed or reset.
  DeviceRemoved,
  /// The session was disconnected.
  SessionChanged,
  /// Any other failure.
  Failed,
}

/// Classifies an `HRESULT` returned by the duplication APIs.
///
/// This is pure so the mapping is unit-tested without a desktop.
#[must_use]
pub const fn classify_acquire(code: HRESULT) -> AcquireClass {
  if code.0 == 0 {
    AcquireClass::Frame
  } else if code.0 == DXGI_ERROR_WAIT_TIMEOUT.0 {
    AcquireClass::Timeout
  } else if code.0 == DXGI_ERROR_ACCESS_LOST.0 {
    AcquireClass::AccessLost
  } else if code.0 == DXGI_ERROR_DEVICE_REMOVED.0
    || code.0 == DXGI_ERROR_DEVICE_RESET.0
  {
    AcquireClass::DeviceRemoved
  } else if code.0 == DXGI_ERROR_SESSION_DISCONNECTED.0 {
    AcquireClass::SessionChanged
  } else {
    AcquireClass::Failed
  }
}

/// Rotation of the duplicated output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputRotation {
  /// Upright image.
  Identity,
  /// Image rotated 90 degrees for display.
  Rotate90,
  /// Image rotated 180 degrees for display.
  Rotate180,
  /// Image rotated 270 degrees for display.
  Rotate270,
  /// DXGI reported no rotation information.
  Unspecified,
}

impl OutputRotation {
  /// Maps the DXGI rotation value.
  #[must_use]
  pub const fn from_dxgi(rotation: DXGI_MODE_ROTATION) -> Self {
    if rotation.0 == DXGI_MODE_ROTATION_IDENTITY.0 {
      Self::Identity
    } else if rotation.0 == DXGI_MODE_ROTATION_ROTATE90.0 {
      Self::Rotate90
    } else if rotation.0 == DXGI_MODE_ROTATION_ROTATE180.0 {
      Self::Rotate180
    } else if rotation.0 == DXGI_MODE_ROTATION_ROTATE270.0 {
      Self::Rotate270
    } else {
      Self::Unspecified
    }
  }

  /// Whether the desktop axes match the surface axes.
  ///
  /// A 90 or 270 degree rotation swaps width and height.
  #[must_use]
  pub const fn keeps_axes(self) -> bool {
    matches!(self, Self::Identity | Self::Rotate180)
  }

  /// Whether a 1:1 presentation needs no rotation transform.
  #[must_use]
  pub const fn is_upright(self) -> bool {
    matches!(self, Self::Identity)
  }

  /// Short name used in reports.
  #[must_use]
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Identity => "identity",
      Self::Rotate90 => "rotate90",
      Self::Rotate180 => "rotate180",
      Self::Rotate270 => "rotate270",
      Self::Unspecified => "unspecified",
    }
  }
}

/// Metadata of the duplicated output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputInfo {
  /// Output rectangle in virtual-screen coordinates.
  pub bounds: RECT,
  /// Width of the display mode.
  pub mode_width: u32,
  /// Height of the display mode.
  pub mode_height: u32,
  /// Pixel format of the desktop image.
  pub format: DXGI_FORMAT,
  /// Rotation of the output.
  pub rotation: OutputRotation,
  /// Whether the output is attached to the desktop.
  pub attached: bool,
}

impl OutputInfo {
  /// Validates the metadata before a frame is used.
  ///
  /// # Errors
  ///
  /// Returns [`CaptureError::UnsupportedMode`] for a detached output,
  /// empty dimensions, a non-BGRA format, an unknown rotation or a mode
  /// that does not match the desktop bounds (a scaled or cloned output
  /// would break the 1:1 mapping).
  pub fn validate(&self) -> Result<(), CaptureError> {
    let desktop_width =
      i64::from(self.bounds.right) - i64::from(self.bounds.left);
    let desktop_height =
      i64::from(self.bounds.bottom) - i64::from(self.bounds.top);

    if !self.attached
      || self.mode_width == 0
      || self.mode_height == 0
      || desktop_width <= 0
      || desktop_height <= 0
      || self.rotation == OutputRotation::Unspecified
    {
      return Err(CaptureError::UnsupportedMode);
    }

    if self.format != DXGI_FORMAT_B8G8R8A8_UNORM {
      return Err(CaptureError::UnsupportedMode);
    }

    let (expected_width, expected_height) = if self.rotation.keeps_axes() {
      (desktop_width, desktop_height)
    } else {
      (desktop_height, desktop_width)
    };

    if i64::from(self.mode_width) != expected_width
      || i64::from(self.mode_height) != expected_height
    {
      return Err(CaptureError::UnsupportedMode);
    }

    Ok(())
  }

  /// Size of the desktop image in pixels.
  #[must_use]
  pub const fn image_size(&self) -> (u32, u32) {
    if self.rotation.keeps_axes() {
      (self.mode_width, self.mode_height)
    } else {
      (self.mode_height, self.mode_width)
    }
  }
}

/// Tag identifying one switch on one capture generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwitchTag {
  /// Monotonic switch identifier assigned by the scenario.
  pub switch_id: u64,
  /// Generation of the capture session the frame belongs to.
  pub generation: u64,
}

impl SwitchTag {
  /// Creates a tag.
  #[must_use]
  pub const fn new(switch_id: u64, generation: u64) -> Self {
    Self {
      switch_id,
      generation,
    }
  }

  /// Whether `candidate` describes the same switch and generation.
  #[must_use]
  pub const fn accepts(self, candidate: Self) -> bool {
    self.switch_id == candidate.switch_id
      && self.generation == candidate.generation
  }
}

/// Metadata of one acquired frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameInfo {
  /// Timestamp of the last desktop present, `0` when none happened.
  pub last_present_time: i64,
  /// Timestamp of the last pointer update, `0` when none happened.
  pub last_mouse_update_time: i64,
  /// Desktop image updates accumulated since the previous acquisition.
  pub accumulated_frames: u32,
  /// Whether the dirty rectangles were coalesced.
  pub rects_coalesced: bool,
  /// Whether protected content was masked out of the image.
  pub protected_content_masked_out: bool,
  /// Pointer position, in desktop coordinates.
  pub pointer_x: i32,
  /// Pointer position, in desktop coordinates.
  pub pointer_y: i32,
  /// Whether the pointer is visible.
  pub pointer_visible: bool,
  /// Size of the frame metadata.
  pub total_metadata_buffer_size: u32,
  /// Size of the pointer shape, `0` when the shape did not change.
  pub pointer_shape_buffer_size: u32,
}

impl From<DXGI_OUTDUPL_FRAME_INFO> for FrameInfo {
  fn from(info: DXGI_OUTDUPL_FRAME_INFO) -> Self {
    Self {
      last_present_time: info.LastPresentTime,
      last_mouse_update_time: info.LastMouseUpdateTime,
      accumulated_frames: info.AccumulatedFrames,
      rects_coalesced: info.RectsCoalesced.as_bool(),
      protected_content_masked_out: info
        .ProtectedContentMaskedOut
        .as_bool(),
      pointer_x: info.PointerPosition.Position.x,
      pointer_y: info.PointerPosition.Position.y,
      pointer_visible: info.PointerPosition.Visible.as_bool(),
      total_metadata_buffer_size: info.TotalMetadataBufferSize,
      pointer_shape_buffer_size: info.PointerShapeBufferSize,
    }
  }
}

impl FrameInfo {
  /// Whether the frame only changed the pointer.
  ///
  /// Such a frame carries no new desktop image and is insufficient as a
  /// departure image.
  #[must_use]
  pub const fn pointer_only(&self) -> bool {
    self.accumulated_frames == 0 && self.last_present_time == 0
  }

  /// Whether the pointer was updated or its shape changed.
  #[must_use]
  pub const fn has_pointer_update(&self) -> bool {
    self.last_mouse_update_time != 0 || self.pointer_shape_buffer_size != 0
  }

  /// Classification of the frame before it is used.
  #[must_use]
  pub const fn verdict(&self) -> FrameVerdict {
    if self.protected_content_masked_out {
      FrameVerdict::ProtectedContent
    } else if self.accumulated_frames == 0 {
      FrameVerdict::NoImageUpdate
    } else {
      FrameVerdict::Usable
    }
  }
}

/// Whether a frame can be used as a desktop image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameVerdict {
  /// The frame has a desktop image update.
  Usable,
  /// No desktop image update: pointer-only or an empty accumulation.
  NoImageUpdate,
  /// Protected content was masked out of the image.
  ProtectedContent,
}

impl FrameVerdict {
  /// Short name used in reports.
  #[must_use]
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Usable => "usable",
      Self::NoImageUpdate => "no_image_update",
      Self::ProtectedContent => "protected_content",
    }
  }
}

/// A frame that was released without being used.
#[derive(Clone, Copy, Debug)]
pub struct SkippedFrame {
  /// Why the frame was not usable.
  pub reason: FrameVerdict,
  /// Metadata of the skipped frame.
  pub info: FrameInfo,
}

/// Result of one acquisition.
pub enum Acquisition<'a> {
  /// A validated desktop frame; copy from it, then let it drop.
  Frame(AcquiredFrame<'a>),
  /// No frame within the timeout; normal on a static desktop.
  Timeout,
  /// A frame arrived without a usable desktop image; it was released.
  Skipped(SkippedFrame),
}

impl fmt::Debug for Acquisition<'_> {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Frame(frame) => formatter
        .debug_struct("Frame")
        .field("tag", &frame.tag)
        .field("info", &frame.info)
        .field("size", &(frame.width, frame.height))
        .finish(),
      Self::Timeout => formatter.write_str("Timeout"),
      Self::Skipped(skipped) => skipped.fmt(formatter),
    }
  }
}

/// Private GPU copy of a desktop rectangle.
///
/// The texture is owned by the probe, not borrowed from the duplication,
/// so it stays valid after the frame is released.
#[derive(Clone)]
pub struct CapturedImage {
  /// Private texture holding the copy.
  texture: ID3D11Texture2D,
  /// Tag of the frame the copy came from.
  tag: SwitchTag,
  /// Copied rectangle, in surface coordinates.
  rect: RECT,
  /// Width of the copy.
  width: u32,
  /// Height of the copy.
  height: u32,
  /// Pixel format of the copy.
  format: DXGI_FORMAT,
}

impl CapturedImage {
  /// The private texture.
  #[must_use]
  pub fn texture(&self) -> &ID3D11Texture2D {
    &self.texture
  }

  /// Tag of the frame the copy came from.
  #[must_use]
  pub const fn tag(&self) -> SwitchTag {
    self.tag
  }

  /// Copied rectangle, in surface coordinates.
  #[must_use]
  pub const fn rect(&self) -> RECT {
    self.rect
  }

  /// Size of the copy.
  #[must_use]
  pub const fn size(&self) -> (u32, u32) {
    (self.width, self.height)
  }

  /// Pixel format of the copy.
  #[must_use]
  pub const fn format(&self) -> DXGI_FORMAT {
    self.format
  }

  /// Bytes allocated by the copy (four bytes per pixel).
  #[must_use]
  pub const fn bytes(&self) -> u64 {
    self.width as u64 * self.height as u64 * 4
  }
}

impl fmt::Debug for CapturedImage {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("CapturedImage")
      .field("tag", &self.tag)
      .field("rect", &self.rect)
      .field("size", &(self.width, self.height))
      .field("format", &self.format)
      .finish()
  }
}

/// One live duplication session owned by a single thread.
pub struct DesktopDuplication {
  /// DXGI output index the session was opened on.
  output_index: u32,
  /// Device, context and duplication, or `None` after a loss or close.
  inner: Option<Inner>,
  /// Generation of the current session; increases on every drop.
  generation: u64,
  /// Thread that created the session.
  owner: ThreadId,
  /// Whether [`DesktopDuplication::close`] was called.
  closed: bool,
  /// Last failure, cached for the rebuild backoff.
  last_error: Option<CaptureError>,
  /// Earliest time of the next lazy rebuild attempt.
  retry_after: Option<Instant>,
  /// Timings of the last successful open.
  open_timings: OpenTimings,
  /// Number of successful opens (the first one included).
  opens: u32,
}

/// Device, immediate context and duplication of one session.
///
/// The duplication is declared first so it is dropped before the device it
/// was created from.
struct Inner {
  /// Desktop duplication of the output.
  duplication: IDXGIOutputDuplication,
  /// Immediate context of `device`.
  context: ID3D11DeviceContext,
  /// D3D11 device created on the adapter that owns the output.
  device: ID3D11Device,
  /// Metadata of the output.
  output: OutputInfo,
}

/// Setup timings of one open, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OpenTimings {
  /// Adapter and output enumeration.
  pub output_lookup_ms: f64,
  /// D3D11 device and immediate context creation.
  pub device_ms: f64,
  /// `DuplicateOutput` and metadata validation.
  pub duplication_ms: f64,
}

impl OpenTimings {
  /// Sum of the phases.
  #[must_use]
  pub fn total_ms(&self) -> f64 {
    self.output_lookup_ms + self.device_ms + self.duplication_ms
  }
}

impl DesktopDuplication {
  /// Opens a duplication session on the `output_index`-th output of the
  /// desktop (DXGI enumeration order, adapters first).
  ///
  /// The D3D11 device is created on the adapter that owns the output.
  ///
  /// # Errors
  ///
  /// Returns a typed [`CaptureError`] when the output does not exist, the
  /// device cannot be created, the output cannot be duplicated or its
  /// metadata cannot be presented.
  pub fn open(output_index: u32) -> Result<Self, CaptureError> {
    let (inner, open_timings) = open_inner(output_index)?;

    Ok(Self {
      output_index,
      inner: Some(inner),
      generation: 1,
      owner: thread::current().id(),
      closed: false,
      last_error: None,
      retry_after: None,
      open_timings,
      opens: 1,
    })
  }

  /// Index of the primary output in DXGI enumeration order.
  ///
  /// # Errors
  ///
  /// Returns a typed [`CaptureError`] when DXGI cannot be enumerated.
  pub fn primary_output_index() -> Result<u32, CaptureError> {
    let primary = {
      // SAFETY: `MonitorFromPoint` has no preconditions; the primary
      // monitor contains the origin of the virtual screen.
      unsafe {
        MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
      }
    };

    let found = find_in_outputs(|index, _adapter, output| {
      let mut desc = DXGI_OUTPUT_DESC::default();
      // SAFETY: `desc` is a valid writable `DXGI_OUTPUT_DESC`.
      unsafe { output.GetDesc(&raw mut desc) }.map_err(|error| {
        CaptureError::from_dxgi("IDXGIOutput::GetDesc", error)
      })?;
      Ok((desc.Monitor == primary).then_some(index))
    })?;

    found.ok_or(CaptureError::Dxgi {
      stage: "primary_output_index",
      code: DXGI_ERROR_NOT_FOUND,
    })
  }

  /// Tag of a switch on the current generation.
  #[must_use]
  pub const fn tag(&self, switch_id: u64) -> SwitchTag {
    SwitchTag::new(switch_id, self.generation)
  }

  /// Generation of the current session.
  #[must_use]
  pub const fn generation(&self) -> u64 {
    self.generation
  }

  /// Metadata of the output, or `None` when the session is closed or lost.
  #[must_use]
  pub fn output(&self) -> Option<&OutputInfo> {
    self.inner.as_ref().map(|inner| &inner.output)
  }

  /// The D3D11 device, or `None` when the session is closed or lost.
  #[must_use]
  pub fn device(&self) -> Option<&ID3D11Device> {
    self.inner.as_ref().map(|inner| &inner.device)
  }

  /// The immediate context, or `None` when the session is closed or lost.
  #[must_use]
  pub fn context(&self) -> Option<&ID3D11DeviceContext> {
    self.inner.as_ref().map(|inner| &inner.context)
  }

  /// Timings of the last successful open.
  #[must_use]
  pub const fn open_timings(&self) -> OpenTimings {
    self.open_timings
  }

  /// Number of successful opens, including lazy rebuilds.
  #[must_use]
  pub const fn opens(&self) -> u32 {
    self.opens
  }

  /// Whether a duplication is currently held.
  #[must_use]
  pub const fn is_open(&self) -> bool {
    self.inner.is_some()
  }

  /// Acquires one frame, with a bounded wait.
  ///
  /// A timeout is a normal result on a static desktop, not an error. A
  /// pointer-only frame is released and reported as
  /// [`Acquisition::Skipped`]. Every other successful acquisition is
  /// owned by the returned [`AcquiredFrame`] guard, which releases it
  /// exactly once.
  ///
  /// The wait is not cancellable (DXGI offers no cancellation), so callers
  /// that poll a cancel key pass short timeouts in a loop.
  ///
  /// # Errors
  ///
  /// Returns [`CaptureError::WrongThread`] off the owner thread,
  /// [`CaptureError::Closed`] on a closed session,
  /// [`CaptureError::StaleTag`] when `tag` belongs to an older generation,
  /// and the typed DXGI failure when the acquisition fails. Access loss,
  /// device removal and session changes drop the session so it is rebuilt
  /// lazily by the next call.
  pub fn acquire(
    &mut self,
    tag: SwitchTag,
    timeout: Duration,
  ) -> Result<Acquisition<'_>, CaptureError> {
    self.check_owner()?;

    if self.closed {
      return Err(CaptureError::Closed);
    }

    let current = SwitchTag::new(tag.switch_id, self.generation);
    if !current.accepts(tag) {
      return Err(CaptureError::StaleTag {
        expected: current,
        actual: tag,
      });
    }

    self.ensure_open()?;

    let inner = self.inner.as_ref().ok_or(CaptureError::Closed)?;
    let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut resource: Option<IDXGIResource> = None;
    let timeout_ms =
      u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);

    // SAFETY: The frame info and the resource out-parameter are valid
    // writable values and the duplication is alive. Every successful
    // acquisition is released by the guard below.
    let result = unsafe {
      inner.duplication.AcquireNextFrame(
        timeout_ms,
        &raw mut frame_info,
        &raw mut resource,
      )
    };

    if let Err(error) = result {
      // A timeout is an intermediate result inside the caller's budget,
      // not a failure: the caller retries until its deadline.
      if classify_acquire(error.code()) == AcquireClass::Timeout {
        return Ok(Acquisition::Timeout);
      }

      let error = CaptureError::from_dxgi("AcquireNextFrame", error);

      if error.invalidates_session() {
        self.invalidate(error.clone());
      }

      return Err(error);
    }

    let info = FrameInfo::from(frame_info);
    let Some(resource) = resource else {
      // Defensive: a successful call always returns the desktop resource.
      // SAFETY: The frame was just acquired and is released once.
      let _ = unsafe { inner.duplication.ReleaseFrame() };
      return Err(CaptureError::Win32 {
        stage: "AcquireNextFrame",
        message: "succeeded without a desktop resource".to_string(),
      });
    };

    let mut frame = AcquiredFrame {
      session: self,
      tag,
      info,
      resource: Some(resource),
      desktop: None,
      width: 0,
      height: 0,
      format: DXGI_FORMAT_B8G8R8A8_UNORM,
      released: false,
      gpu_work: false,
    };

    match info.verdict() {
      FrameVerdict::Usable => {}
      reason => {
        frame.release();
        return Ok(Acquisition::Skipped(SkippedFrame { reason, info }));
      }
    }

    let desktop = frame
      .resource
      .as_ref()
      .ok_or(CaptureError::Closed)?
      .cast::<ID3D11Texture2D>()
      .map_err(|error| {
        CaptureError::from_dxgi("IDXGIResource cast", error)
      })?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `desc` is a valid writable `D3D11_TEXTURE2D_DESC` and the
    // desktop texture is alive.
    unsafe { desktop.GetDesc(&raw mut desc) };

    if desc.Width == 0 || desc.Height == 0 {
      return Err(CaptureError::UnsupportedMode);
    }

    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
      return Err(CaptureError::UnsupportedMode);
    }

    frame.desktop = Some(desktop);
    frame.width = desc.Width;
    frame.height = desc.Height;
    frame.format = desc.Format;

    Ok(Acquisition::Frame(frame))
  }

  /// Releases the duplication and the device.
  ///
  /// Dropping the COM objects is infallible, so this cannot fail. The
  /// session stays closed afterwards and every call returns
  /// [`CaptureError::Closed`].
  pub fn close(&mut self) {
    self.inner = None;
    self.closed = true;
  }

  /// Checks that the caller runs on the thread that opened the session.
  fn check_owner(&self) -> Result<(), CaptureError> {
    let caller = thread::current().id();

    if caller == self.owner {
      Ok(())
    } else {
      Err(CaptureError::WrongThread {
        owner: self.owner,
        caller,
      })
    }
  }

  /// Reopens the session lazily after a loss, with a retry backoff.
  fn ensure_open(&mut self) -> Result<(), CaptureError> {
    if self.inner.is_some() {
      return Ok(());
    }

    if self.closed {
      return Err(CaptureError::Closed);
    }

    if let (Some(error), Some(retry_after)) =
      (&self.last_error, self.retry_after)
    {
      if Instant::now() < retry_after {
        return Err(error.clone());
      }
    }

    match open_inner(self.output_index) {
      Ok((inner, open_timings)) => {
        self.inner = Some(inner);
        self.open_timings = open_timings;
        self.opens = self.opens.saturating_add(1);
        self.last_error = None;
        self.retry_after = None;
        Ok(())
      }
      Err(error) => {
        self.last_error = Some(error.clone());
        self.retry_after = Some(Instant::now() + REBUILD_BACKOFF);
        Err(error)
      }
    }
  }

  /// Drops the duplication and device after a typed failure.
  fn invalidate(&mut self, error: CaptureError) {
    self.inner = None;
    self.generation = self.generation.saturating_add(1);
    self.last_error = Some(error);
    self.retry_after = Some(Instant::now() + REBUILD_BACKOFF);
  }
}

impl Drop for DesktopDuplication {
  fn drop(&mut self) {
    self.close();
  }
}

/// One successfully acquired desktop frame.
///
/// The guard releases the frame exactly once, including on error paths. It
/// borrows the session, so a second acquisition cannot happen while it is
/// alive.
pub struct AcquiredFrame<'a> {
  /// Session that owns the duplication.
  session: &'a DesktopDuplication,
  /// Tag of the switch the frame was acquired for.
  tag: SwitchTag,
  /// Frame metadata.
  info: FrameInfo,
  /// Borrowed desktop resource, dropped before `ReleaseFrame`.
  resource: Option<IDXGIResource>,
  /// Desktop texture, dropped before `ReleaseFrame`.
  desktop: Option<ID3D11Texture2D>,
  /// Width of the desktop image.
  width: u32,
  /// Height of the desktop image.
  height: u32,
  /// Pixel format of the desktop image.
  format: DXGI_FORMAT,
  /// Whether the frame was already released.
  released: bool,
  /// Whether a GPU copy was queued and must be ordered before reuse.
  gpu_work: bool,
}

impl AcquiredFrame<'_> {
  /// Tag of the switch the frame was acquired for.
  #[must_use]
  pub const fn tag(&self) -> SwitchTag {
    self.tag
  }

  /// Frame metadata.
  #[must_use]
  pub const fn info(&self) -> FrameInfo {
    self.info
  }

  /// Size of the desktop image.
  #[must_use]
  pub const fn desktop_size(&self) -> (u32, u32) {
    (self.width, self.height)
  }

  /// Copies `rect` (surface coordinates) on the GPU into a private
  /// texture.
  ///
  /// The copy is queued on the session's immediate context; it stays valid
  /// after the frame is released because the destination is owned by the
  /// probe.
  ///
  /// # Errors
  ///
  /// Returns [`CaptureError::InvalidRect`] when `rect` does not intersect
  /// the desktop image and the typed D3D11 failure when the copy cannot be
  /// created.
  pub fn copy(
    &mut self,
    rect: RECT,
  ) -> Result<CapturedImage, CaptureError> {
    if self.released {
      return Err(CaptureError::Closed);
    }

    let rect = clamp_rect(rect, self.width, self.height)?;
    let desktop = self.desktop.as_ref().ok_or(CaptureError::Closed)?;
    let session = self.session;
    let device = session.device().ok_or(CaptureError::Closed)?;
    let context = session.context().ok_or(CaptureError::Closed)?;

    let width = u32::try_from(rect.right - rect.left).map_err(|_| {
      CaptureError::InvalidRect {
        rect,
        width: self.width,
        height: self.height,
      }
    })?;
    let height = u32::try_from(rect.bottom - rect.top).map_err(|_| {
      CaptureError::InvalidRect {
        rect,
        width: self.width,
        height: self.height,
      }
    })?;

    let desc = D3D11_TEXTURE2D_DESC {
      Width: width,
      Height: height,
      MipLevels: 1,
      ArraySize: 1,
      Format: self.format,
      SampleDesc: DXGI_SAMPLE_DESC {
        Count: 1,
        Quality: 0,
      },
      Usage: D3D11_USAGE_DEFAULT,
      BindFlags: 0,
      CPUAccessFlags: 0,
      MiscFlags: 0,
    };

    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: `desc` is a valid description and `texture` a valid
    // out-pointer. The returned texture is kept in the image.
    unsafe {
      device.CreateTexture2D(&raw const desc, None, Some(&raw mut texture))
    }
    .map_err(|error| CaptureError::from_d3d("CreateTexture2D", error))?;
    let texture = texture.ok_or(CaptureError::Win32 {
      stage: "CreateTexture2D",
      message: "returned no texture".to_string(),
    })?;

    let source = D3D11_BOX {
      left: u32::try_from(rect.left).unwrap_or(0),
      top: u32::try_from(rect.top).unwrap_or(0),
      front: 0,
      right: u32::try_from(rect.right).unwrap_or(width),
      bottom: u32::try_from(rect.bottom).unwrap_or(height),
      back: 1,
    };

    // SAFETY: Both textures are alive, the source box lies inside the
    // desktop image (validated by `clamp_rect`) and the destination is
    // exactly the box size.
    unsafe {
      context.CopySubresourceRegion(
        &texture,
        0,
        0,
        0,
        0,
        desktop,
        0,
        Some(&raw const source),
      )
    };
    self.gpu_work = true;

    Ok(CapturedImage {
      texture,
      tag: self.tag,
      rect,
      width,
      height,
      format: self.format,
    })
  }

  /// Releases the frame once, ordering queued GPU work first.
  fn release(&mut self) {
    if self.released {
      return;
    }

    self.released = true;

    // Never retain the borrowed desktop resource past `ReleaseFrame`: the
    // texture and the resource are dropped first.
    self.desktop = None;
    self.resource = None;

    if self.gpu_work {
      // Submit the queued copy so the OS cannot hand the desktop surface
      // to a new frame before the GPU read it.
      if let Some(context) = self.session.context() {
        // SAFETY: The context is alive; `Flush` only submits queued work.
        unsafe { context.Flush() };
      }
    }

    if let Some(inner) = &self.session.inner {
      // SAFETY: The frame was acquired by this duplication and is released
      // exactly once, guarded by `released`.
      if let Err(error) = unsafe { inner.duplication.ReleaseFrame() } {
        eprintln!("wa2: ReleaseFrame: {error}");
      }
    }
  }
}

impl Drop for AcquiredFrame<'_> {
  fn drop(&mut self) {
    self.release();
  }
}

/// Clamps `rect` to a surface of `width` x `height`.
///
/// # Errors
///
/// Returns [`CaptureError::InvalidRect`] when the intersection is empty.
pub fn clamp_rect(
  rect: RECT,
  width: u32,
  height: u32,
) -> Result<RECT, CaptureError> {
  let max_x = i32::try_from(width).unwrap_or(i32::MAX);
  let max_y = i32::try_from(height).unwrap_or(i32::MAX);

  let clamped = RECT {
    left: rect.left.clamp(0, max_x),
    top: rect.top.clamp(0, max_y),
    right: rect.right.clamp(0, max_x),
    bottom: rect.bottom.clamp(0, max_y),
  };

  if clamped.right <= clamped.left || clamped.bottom <= clamped.top {
    return Err(CaptureError::InvalidRect {
      rect,
      width,
      height,
    });
  }

  Ok(clamped)
}

/// Enumerates every DXGI output and returns the first visitor result.
///
/// Adapters and their outputs are visited in DXGI enumeration order.
fn find_in_outputs<T>(
  mut visit: impl FnMut(
    u32,
    &IDXGIAdapter,
    &IDXGIOutput,
  ) -> Result<Option<T>, CaptureError>,
) -> Result<Option<T>, CaptureError> {
  // SAFETY: `CreateDXGIFactory1` returns an owned COM interface.
  let factory: IDXGIFactory1 =
    unsafe { CreateDXGIFactory1() }.map_err(|error| {
      CaptureError::from_dxgi("CreateDXGIFactory1", error)
    })?;

  let mut index = 0_u32;
  let mut adapter_index = 0_u32;

  loop {
    // SAFETY: The factory is alive and the index is bounded by the loop.
    let adapter = match unsafe { factory.EnumAdapters(adapter_index) } {
      Ok(adapter) => adapter,
      Err(_) => break,
    };

    let mut output_index = 0_u32;
    loop {
      // SAFETY: The adapter is alive and the index is bounded by the loop.
      let output = match unsafe { adapter.EnumOutputs(output_index) } {
        Ok(output) => output,
        Err(_) => break,
      };

      if let Some(value) = visit(index, &adapter, &output)? {
        return Ok(Some(value));
      }

      index = index.saturating_add(1);
      output_index = output_index.saturating_add(1);
    }

    adapter_index = adapter_index.saturating_add(1);
  }

  Ok(None)
}

/// Finds the adapter and output of a global output index.
fn find_output(
  output_index: u32,
) -> Result<(IDXGIAdapter, IDXGIOutput), CaptureError> {
  let found = find_in_outputs(|index, adapter, output| {
    Ok((index == output_index).then(|| (adapter.clone(), output.clone())))
  })?;

  found.ok_or(CaptureError::Dxgi {
    stage: "find_output",
    code: DXGI_ERROR_NOT_FOUND,
  })
}

/// Opens one duplication session and measures its phases.
fn open_inner(
  output_index: u32,
) -> Result<(Inner, OpenTimings), CaptureError> {
  let qpc = Qpc::new().map_err(|error| CaptureError::Win32 {
    stage: "Qpc::new",
    message: format!("{error:#}"),
  })?;

  let lookup_start = qpc.now();
  let (adapter, output) = find_output(output_index)?;
  let output_lookup_ms = qpc.elapsed_ms(lookup_start);

  let device_start = qpc.now();
  let mut device: Option<ID3D11Device> = None;
  let mut context: Option<ID3D11DeviceContext> = None;
  // 11_1 is deliberately left out: `D3D11CreateDevice` fails with
  // `E_INVALIDARG` when the runtime does not know that feature level, and
  // desktop duplication only needs BGRA support.
  let feature_levels = [
    D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_10_0,
  ];

  // SAFETY: The adapter belongs to a live factory, the feature-level array
  // is valid for the call and both out-pointers are writable. Passing an
  // explicit adapter requires `D3D_DRIVER_TYPE_UNKNOWN`.
  unsafe {
    D3D11CreateDevice(
      &adapter,
      D3D_DRIVER_TYPE_UNKNOWN,
      HMODULE::default(),
      D3D11_CREATE_DEVICE_BGRA_SUPPORT,
      Some(&feature_levels),
      D3D11_SDK_VERSION,
      Some(&raw mut device),
      None,
      Some(&raw mut context),
    )
  }
  .map_err(|error| CaptureError::from_d3d("D3D11CreateDevice", error))?;

  let device = device.ok_or(CaptureError::Win32 {
    stage: "D3D11CreateDevice",
    message: "returned no device".to_string(),
  })?;
  let context = context.ok_or(CaptureError::Win32 {
    stage: "D3D11CreateDevice",
    message: "returned no immediate context".to_string(),
  })?;
  let device_ms = qpc.elapsed_ms(device_start);

  let duplication_start = qpc.now();
  let output1: IDXGIOutput1 = output
    .cast()
    .map_err(|error| CaptureError::from_dxgi("IDXGIOutput1", error))?;

  // SAFETY: The device was created on the adapter that owns the output,
  // with BGRA support, as `DuplicateOutput` requires.
  let duplication = unsafe { output1.DuplicateOutput(&device) }
    .map_err(|error| CaptureError::from_dxgi("DuplicateOutput", error))?;

  let mut duplication_desc = DXGI_OUTDUPL_DESC::default();
  // SAFETY: `duplication_desc` is a valid writable `DXGI_OUTDUPL_DESC`.
  unsafe { duplication.GetDesc(&raw mut duplication_desc) };

  let mut output_desc = DXGI_OUTPUT_DESC::default();
  // SAFETY: `output_desc` is a valid writable `DXGI_OUTPUT_DESC`.
  unsafe { output.GetDesc(&raw mut output_desc) }.map_err(|error| {
    CaptureError::from_dxgi("IDXGIOutput::GetDesc", error)
  })?;

  let info = OutputInfo {
    bounds: output_desc.DesktopCoordinates,
    mode_width: duplication_desc.ModeDesc.Width,
    mode_height: duplication_desc.ModeDesc.Height,
    format: duplication_desc.ModeDesc.Format,
    rotation: OutputRotation::from_dxgi(duplication_desc.Rotation),
    attached: output_desc.AttachedToDesktop.as_bool(),
  };
  info.validate()?;
  let duplication_ms = qpc.elapsed_ms(duplication_start);

  Ok((
    Inner {
      duplication,
      context,
      device,
      output: info,
    },
    OpenTimings {
      output_lookup_ms,
      device_ms,
      duplication_ms,
    },
  ))
}

#[cfg(test)]
mod tests {
  use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_UNSPECIFIED;

  use super::*;

  /// Builds a rectangle.
  fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
      left,
      top,
      right,
      bottom,
    }
  }

  /// Builds valid default output metadata.
  fn output() -> OutputInfo {
    OutputInfo {
      bounds: rect(0, 0, 1920, 1080),
      mode_width: 1920,
      mode_height: 1080,
      format: DXGI_FORMAT_B8G8R8A8_UNORM,
      rotation: OutputRotation::Identity,
      attached: true,
    }
  }

  #[test]
  fn switch_tags_reject_other_switch_or_generation() {
    let tag = SwitchTag::new(7, 3);

    assert!(tag.accepts(SwitchTag::new(7, 3)));
    assert!(!tag.accepts(SwitchTag::new(8, 3)));
    assert!(!tag.accepts(SwitchTag::new(7, 4)));
  }

  #[test]
  fn acquire_hresults_are_classified() {
    assert_eq!(classify_acquire(HRESULT(0)), AcquireClass::Frame);
    assert_eq!(
      classify_acquire(DXGI_ERROR_WAIT_TIMEOUT),
      AcquireClass::Timeout
    );
    assert_eq!(
      classify_acquire(DXGI_ERROR_ACCESS_LOST),
      AcquireClass::AccessLost
    );
    assert_eq!(
      classify_acquire(DXGI_ERROR_DEVICE_REMOVED),
      AcquireClass::DeviceRemoved
    );
    assert_eq!(
      classify_acquire(DXGI_ERROR_DEVICE_RESET),
      AcquireClass::DeviceRemoved
    );
    assert_eq!(
      classify_acquire(DXGI_ERROR_SESSION_DISCONNECTED),
      AcquireClass::SessionChanged
    );
    assert_eq!(
      classify_acquire(HRESULT(-2_000_000_000)),
      AcquireClass::Failed
    );
  }

  #[test]
  fn pointer_only_frames_are_not_usable() {
    let pointer_only = FrameInfo {
      accumulated_frames: 0,
      last_present_time: 0,
      last_mouse_update_time: 12,
      pointer_shape_buffer_size: 1024,
      ..FrameInfo::default()
    };

    assert!(pointer_only.pointer_only());
    assert!(pointer_only.has_pointer_update());
    assert_eq!(pointer_only.verdict(), FrameVerdict::NoImageUpdate);
  }

  #[test]
  fn frames_with_accumulated_images_are_usable() {
    let frame = FrameInfo {
      accumulated_frames: 2,
      last_present_time: 99,
      ..FrameInfo::default()
    };

    assert!(!frame.pointer_only());
    assert_eq!(frame.verdict(), FrameVerdict::Usable);
  }

  #[test]
  fn protected_content_is_rejected() {
    let frame = FrameInfo {
      accumulated_frames: 1,
      protected_content_masked_out: true,
      ..FrameInfo::default()
    };

    assert_eq!(frame.verdict(), FrameVerdict::ProtectedContent);
  }

  #[test]
  fn rects_are_clamped_to_the_surface() {
    assert_eq!(
      clamp_rect(rect(10, 10, 100, 100), 1920, 1080).unwrap(),
      rect(10, 10, 100, 100)
    );
    assert_eq!(
      clamp_rect(rect(-10, -10, 100, 100), 1920, 1080).unwrap(),
      rect(0, 0, 100, 100)
    );
    assert_eq!(
      clamp_rect(rect(1900, 1000, 5000, 5000), 1920, 1080).unwrap(),
      rect(1900, 1000, 1920, 1080)
    );
  }

  #[test]
  fn rects_outside_the_surface_are_rejected() {
    assert!(clamp_rect(rect(2000, 0, 2100, 10), 1920, 1080).is_err());
    assert!(clamp_rect(rect(10, 10, 10, 20), 1920, 1080).is_err());
    assert!(clamp_rect(rect(20, 20, 10, 10), 1920, 1080).is_err());
    assert!(clamp_rect(rect(0, 0, 10, 10), 0, 0).is_err());
  }

  #[test]
  fn rotation_metadata_maps_every_dxgi_value() {
    assert_eq!(
      OutputRotation::from_dxgi(DXGI_MODE_ROTATION_IDENTITY),
      OutputRotation::Identity
    );
    assert_eq!(
      OutputRotation::from_dxgi(DXGI_MODE_ROTATION_ROTATE90),
      OutputRotation::Rotate90
    );
    assert_eq!(
      OutputRotation::from_dxgi(DXGI_MODE_ROTATION_ROTATE180),
      OutputRotation::Rotate180
    );
    assert_eq!(
      OutputRotation::from_dxgi(DXGI_MODE_ROTATION_ROTATE270),
      OutputRotation::Rotate270
    );
    assert_eq!(
      OutputRotation::from_dxgi(DXGI_MODE_ROTATION_UNSPECIFIED),
      OutputRotation::Unspecified
    );
  }

  #[test]
  fn rotation_decides_axis_mapping_and_presentability() {
    assert!(OutputRotation::Identity.keeps_axes());
    assert!(OutputRotation::Identity.is_upright());
    assert!(OutputRotation::Rotate180.keeps_axes());
    assert!(!OutputRotation::Rotate180.is_upright());
    assert!(!OutputRotation::Rotate90.keeps_axes());
    assert!(!OutputRotation::Rotate90.is_upright());
    assert!(!OutputRotation::Rotate270.keeps_axes());
    assert!(!OutputRotation::Unspecified.keeps_axes());
  }

  #[test]
  fn valid_output_metadata_passes() {
    let output = output();

    assert!(output.validate().is_ok());
    assert_eq!(output.image_size(), (1920, 1080));
  }

  #[test]
  fn rotated_output_metadata_swaps_dimensions() {
    let rotated = OutputInfo {
      bounds: rect(0, 0, 1080, 1920),
      mode_width: 1920,
      mode_height: 1080,
      rotation: OutputRotation::Rotate90,
      ..output()
    };

    assert!(rotated.validate().is_ok());
    assert_eq!(rotated.image_size(), (1080, 1920));
    assert!(!rotated.rotation.is_upright());
  }

  #[test]
  fn degenerate_output_metadata_is_rejected() {
    let detached = OutputInfo {
      attached: false,
      ..output()
    };
    assert!(detached.validate().is_err());

    let empty = OutputInfo {
      mode_width: 0,
      ..output()
    };
    assert!(empty.validate().is_err());

    let wrong_format = OutputInfo {
      format: DXGI_FORMAT::default(),
      ..output()
    };
    assert!(wrong_format.validate().is_err());

    let mismatched = OutputInfo {
      mode_width: 1280,
      ..output()
    };
    assert!(mismatched.validate().is_err());

    let unspecified = OutputInfo {
      rotation: OutputRotation::Unspecified,
      ..output()
    };
    assert!(unspecified.validate().is_err());
  }
}
