//! Snapshot cache for scenario C2: pure bookkeeping around opaque GPU
//! snapshot payloads.
//!
//! The cache is deliberately free of GPU and window calls, so it can be
//! unit-tested with a fake clock. A [`Payload`] is an opaque GPU handle
//! plus a byte count. The cache never reads pixels, window titles or
//! application identifiers, never writes a payload to disk and never logs
//! one; in the real probe the payload owns a volatile GPU resource that is
//! released when the payload is dropped.
//!
//! # Identity and revalidation
//!
//! A [`CacheKey`] identifies a snapshot by session, output, workspace and
//! layout generation. Every use revalidates the entry's
//! [`SnapshotLayout`]: dimensions, DPI, rotation, pixel format, monitor
//! bounds and work area must all still match the current desktop,
//! otherwise the entry is dropped.
//!
//! # Freshness and invalidation
//!
//! Each entry stores its capture [`Timestamp`] and the [`Generation`] it
//! was captured in. A lookup is a hit only while the entry is at most
//! [`CacheConfig::max_age`] old (exactly at the limit is still eligible)
//! and its generation is still current.
//!
//! A timer alone proves nothing about a hidden application's contents: an
//! app can repaint while hidden without telling the window manager. Every
//! invalidation event therefore bumps the generation and drops every
//! entry. A late capture reply is rejected by generation, never accepted
//! because its timestamp looks fresh. The generation is global on purpose:
//! an event whose exact scope is uncertain rejects every earlier image
//! instead of risking a stale one. The scenario measures what that costs
//! in warm hits.
//!
//! # Budget
//!
//! At most [`DEFAULT_MAX_ENTRIES`] entries and [`DEFAULT_MAX_BYTES`] bytes
//! of payload are retained, whichever binds first. Least recently used
//! unpinned entries are evicted. In-flight captures are pinned: their
//! transient buffer counts against the same byte budget but is reported
//! separately from the retained allocation of cached entries.

use std::{
  cell::Cell,
  collections::{BTreeMap, BTreeSet},
  error::Error,
  fmt,
  time::{Duration, Instant},
};

/// Default age limit of a cached snapshot (V2 plan §C2: start with 2 s).
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(2);

/// Default maximum number of retained entries.
pub const DEFAULT_MAX_ENTRIES: usize = 3;

/// Default maximum payload bytes (32 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Bytes per pixel of the modelled BGRA8 snapshot format.
pub const BYTES_PER_PIXEL_BGRA8: u64 = 4;

/// How many released ticket ids are remembered for duplicate detection.
///
/// A duplicate reply usually arrives right after the first one; older ids
/// are forgotten so the bookkeeping stays bounded for a long session. A
/// forgotten duplicate is still rejected, just reported as unknown.
const RELEASED_HISTORY: usize = 64;

/// Stable identity of a workspace.
///
/// The probe maps GlideWM's workspace UUID to these 16 bytes; nothing else
/// (no name, no window title) is part of the identity.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceId([u8; 16]);

impl WorkspaceId {
  /// Identity from its raw 16 bytes.
  #[must_use]
  pub const fn from_bytes(bytes: [u8; 16]) -> Self {
    Self(bytes)
  }

  /// Identity from a `u128` (the upper 96 bits are zero).
  #[must_use]
  pub const fn from_u128(value: u128) -> Self {
    Self(value.to_be_bytes())
  }

  /// Raw 16 bytes.
  #[must_use]
  pub const fn bytes(self) -> [u8; 16] {
    self.0
  }

  /// The identity as a `u128`.
  #[must_use]
  pub const fn to_u128(self) -> u128 {
    u128::from_be_bytes(self.0)
  }
}

impl fmt::Display for WorkspaceId {
  /// Lowercase hex, 32 characters.
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    for byte in self.0 {
      write!(formatter, "{byte:02x}")?;
    }
    Ok(())
  }
}

impl fmt::Debug for WorkspaceId {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "WorkspaceId({self})")
  }
}

/// Identity of a monitor/output as reported by the platform layer.
#[derive(
  Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
pub struct OutputId(u64);

impl OutputId {
  /// Wraps a platform output identifier.
  #[must_use]
  pub const fn new(value: u64) -> Self {
    Self(value)
  }

  /// The wrapped identifier.
  #[must_use]
  pub const fn value(self) -> u64 {
    self.0
  }
}

/// Identity of a desktop session (logon session / user).
#[derive(
  Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
pub struct SessionId(u64);

impl SessionId {
  /// Wraps a session identifier.
  #[must_use]
  pub const fn new(value: u64) -> Self {
    Self(value)
  }

  /// The wrapped identifier.
  #[must_use]
  pub const fn value(self) -> u64 {
    self.0
  }
}

/// Monotonically increasing layout generation.
///
/// Every invalidation event produces a new generation. Values are only
/// ever compared for equality; a wrapping counter is safe because an
/// invalidation also drops every entry and cancels every capture of the
/// old generation.
#[derive(
  Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
pub struct Generation(u64);

impl Generation {
  /// The generation before the first invalidation.
  pub const ZERO: Self = Self(0);

  /// The wrapped counter value.
  #[must_use]
  pub const fn value(self) -> u64 {
    self.0
  }

  /// The next generation.
  #[must_use]
  fn next(self) -> Self {
    Self(self.0.wrapping_add(1))
  }
}

impl fmt::Display for Generation {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "{}", self.0)
  }
}

/// A moment on the cache clock.
///
/// Durations since an arbitrary monotonic origin; never a wall-clock time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp(Duration);

impl Timestamp {
  /// The zero point of the clock.
  pub const ZERO: Self = Self(Duration::ZERO);

  /// A timestamp at `value` after the origin.
  #[must_use]
  pub const fn from_duration(value: Duration) -> Self {
    Self(value)
  }

  /// The duration since the origin.
  #[must_use]
  pub const fn as_duration(self) -> Duration {
    self.0
  }

  /// Time elapsed between `earlier` and `self` (zero when out of order).
  #[must_use]
  pub fn duration_since(self, earlier: Self) -> Duration {
    self.0.saturating_sub(earlier.0)
  }

  /// This timestamp moved forward by `by`.
  #[must_use]
  pub fn saturating_add(self, by: Duration) -> Self {
    Self(self.0.saturating_add(by))
  }
}

/// Monotonic time source of the cache.
///
/// Injected so expiry, ages and LRU order are deterministic in tests.
pub trait Clock {
  /// The current point on the clock.
  fn now(&self) -> Timestamp;
}

/// Real clock backed by [`Instant`].
#[derive(Clone, Copy, Debug)]
pub struct SystemClock {
  origin: Instant,
}

impl SystemClock {
  /// Creates a clock starting now.
  #[must_use]
  pub fn new() -> Self {
    Self {
      origin: Instant::now(),
    }
  }
}

impl Default for SystemClock {
  fn default() -> Self {
    Self::new()
  }
}

impl Clock for SystemClock {
  fn now(&self) -> Timestamp {
    Timestamp::from_duration(self.origin.elapsed())
  }
}

/// Manually advanced clock for deterministic tests.
#[derive(Debug, Default)]
pub struct FakeClock {
  now: Cell<Duration>,
}

impl FakeClock {
  /// A clock at zero.
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// A clock already at `value`.
  #[must_use]
  pub fn at(value: Duration) -> Self {
    Self {
      now: Cell::new(value),
    }
  }

  /// Moves the clock forward by `by`.
  pub fn advance(&self, by: Duration) {
    self.set(self.now.get() + by);
  }

  /// Sets the clock to `value` (never moves it backwards in a test).
  pub fn set(&self, value: Duration) {
    self.now.set(value);
  }

  /// The current value.
  #[must_use]
  pub fn elapsed(&self) -> Duration {
    self.now.get()
  }
}

impl Clock for FakeClock {
  fn now(&self) -> Timestamp {
    Timestamp::from_duration(self.now.get())
  }
}

/// Pixel dimensions of a snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct PixelSize {
  /// Width in pixels.
  pub width: u32,
  /// Height in pixels.
  pub height: u32,
}

impl PixelSize {
  /// Dimensions from width and height.
  #[must_use]
  pub const fn new(width: u32, height: u32) -> Self {
    Self { width, height }
  }

  /// Payload bytes of a BGRA8 image of this size.
  #[must_use]
  pub fn bytes_bgra8(self) -> u64 {
    u64::from(self.width)
      .saturating_mul(u64::from(self.height))
      .saturating_mul(BYTES_PER_PIXEL_BGRA8)
  }
}

/// Integer rectangle in virtual-screen coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct MonitorRect {
  /// Left edge.
  pub left: i32,
  /// Top edge.
  pub top: i32,
  /// Right edge (exclusive).
  pub right: i32,
  /// Bottom edge (exclusive).
  pub bottom: i32,
}

impl MonitorRect {
  /// Rectangle from its edges.
  #[must_use]
  pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
    Self {
      left,
      top,
      right,
      bottom,
    }
  }

  /// Width in pixels (zero for inverted rectangles).
  #[must_use]
  pub fn width(self) -> i32 {
    self.right.saturating_sub(self.left).max(0)
  }

  /// Height in pixels (zero for inverted rectangles).
  #[must_use]
  pub fn height(self) -> i32 {
    self.bottom.saturating_sub(self.top).max(0)
  }
}

/// Display rotation of the captured output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rotation {
  /// Not rotated.
  #[default]
  Identity,
  /// Rotated by 90 degrees.
  Rotate90,
  /// Rotated by 180 degrees.
  Rotate180,
  /// Rotated by 270 degrees.
  Rotate270,
}

impl fmt::Display for Rotation {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    let name = match self {
      Self::Identity => "identity",
      Self::Rotate90 => "rotate90",
      Self::Rotate180 => "rotate180",
      Self::Rotate270 => "rotate270",
    };
    formatter.write_str(name)
  }
}

/// Pixel format of the snapshot payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum PixelFormat {
  /// 8-bit BGRA, the composition surface format.
  #[default]
  Bgra8,
}

impl fmt::Display for PixelFormat {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Bgra8 => formatter.write_str("bgra8"),
    }
  }
}

/// Everything about a snapshot that must still match the desktop at use.
///
/// A cached image is only valid for the exact geometry, DPI, rotation,
/// format, monitor bounds and work area it was captured with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotLayout {
  /// Image dimensions.
  pub size: PixelSize,
  /// Effective DPI of the output.
  pub dpi: u32,
  /// Display rotation.
  pub rotation: Rotation,
  /// Pixel format.
  pub format: PixelFormat,
  /// Monitor bounds in virtual-screen coordinates.
  pub monitor_bounds: MonitorRect,
  /// Work area (bounds minus taskbar and app bars).
  pub work_area: MonitorRect,
}

impl SnapshotLayout {
  /// A layout for `size` at `dpi`, with monitor bounds covering the image
  /// and the work area equal to the bounds.
  #[must_use]
  pub fn new(size: PixelSize, dpi: u32) -> Self {
    let width = i32::try_from(size.width).unwrap_or(i32::MAX);
    let height = i32::try_from(size.height).unwrap_or(i32::MAX);
    let bounds = MonitorRect::new(0, 0, width, height);

    Self {
      size,
      dpi,
      rotation: Rotation::Identity,
      format: PixelFormat::Bgra8,
      monitor_bounds: bounds,
      work_area: bounds,
    }
  }

  /// Same layout with other dimensions.
  #[must_use]
  pub const fn with_size(mut self, size: PixelSize) -> Self {
    self.size = size;
    self
  }

  /// Same layout with another DPI.
  #[must_use]
  pub const fn with_dpi(mut self, dpi: u32) -> Self {
    self.dpi = dpi;
    self
  }

  /// Same layout with another rotation.
  #[must_use]
  pub const fn with_rotation(mut self, rotation: Rotation) -> Self {
    self.rotation = rotation;
    self
  }

  /// Same layout with another pixel format.
  #[must_use]
  pub const fn with_format(mut self, format: PixelFormat) -> Self {
    self.format = format;
    self
  }

  /// Same layout with other monitor bounds.
  #[must_use]
  pub const fn with_monitor_bounds(mut self, bounds: MonitorRect) -> Self {
    self.monitor_bounds = bounds;
    self
  }

  /// Same layout with another work area.
  #[must_use]
  pub const fn with_work_area(mut self, work_area: MonitorRect) -> Self {
    self.work_area = work_area;
    self
  }

  /// Payload bytes of the image.
  #[must_use]
  pub fn bytes(self) -> u64 {
    self.size.bytes_bgra8()
  }

  /// Checks every identity-relevant field against the current desktop.
  ///
  /// # Errors
  ///
  /// Returns the first field that differs, in the order dimensions, DPI,
  /// rotation, format, monitor bounds, work area.
  pub fn revalidate(&self, current: &Self) -> Result<(), LayoutMismatch> {
    if self.size != current.size {
      return Err(LayoutMismatch::Dimensions {
        cached: self.size,
        current: current.size,
      });
    }
    if self.dpi != current.dpi {
      return Err(LayoutMismatch::Dpi {
        cached: self.dpi,
        current: current.dpi,
      });
    }
    if self.rotation != current.rotation {
      return Err(LayoutMismatch::Rotation {
        cached: self.rotation,
        current: current.rotation,
      });
    }
    if self.format != current.format {
      return Err(LayoutMismatch::Format {
        cached: self.format,
        current: current.format,
      });
    }
    if self.monitor_bounds != current.monitor_bounds {
      return Err(LayoutMismatch::MonitorBounds {
        cached: self.monitor_bounds,
        current: current.monitor_bounds,
      });
    }
    if self.work_area != current.work_area {
      return Err(LayoutMismatch::WorkArea {
        cached: self.work_area,
        current: current.work_area,
      });
    }
    Ok(())
  }
}

/// One field of a [`SnapshotLayout`] that no longer matches the desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutMismatch {
  /// Image dimensions changed.
  Dimensions {
    /// Layout stored with the entry.
    cached: PixelSize,
    /// Current desktop layout.
    current: PixelSize,
  },
  /// DPI changed.
  Dpi {
    /// Layout stored with the entry.
    cached: u32,
    /// Current desktop layout.
    current: u32,
  },
  /// Rotation changed.
  Rotation {
    /// Layout stored with the entry.
    cached: Rotation,
    /// Current desktop layout.
    current: Rotation,
  },
  /// Pixel format changed.
  Format {
    /// Layout stored with the entry.
    cached: PixelFormat,
    /// Current desktop layout.
    current: PixelFormat,
  },
  /// Monitor bounds changed.
  MonitorBounds {
    /// Layout stored with the entry.
    cached: MonitorRect,
    /// Current desktop layout.
    current: MonitorRect,
  },
  /// Work area changed.
  WorkArea {
    /// Layout stored with the entry.
    cached: MonitorRect,
    /// Current desktop layout.
    current: MonitorRect,
  },
}

impl fmt::Display for LayoutMismatch {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Dimensions { cached, current } => write!(
        formatter,
        "dimensions {}x{} -> {}x{}",
        cached.width, cached.height, current.width, current.height
      ),
      Self::Dpi { cached, current } => {
        write!(formatter, "dpi {cached} -> {current}")
      }
      Self::Rotation { cached, current } => {
        write!(formatter, "rotation {cached} -> {current}")
      }
      Self::Format { cached, current } => {
        write!(formatter, "format {cached} -> {current}")
      }
      Self::MonitorBounds { cached, current } => write!(
        formatter,
        "monitor bounds ({},{})-({},{}) -> ({},{})-({},{})",
        cached.left,
        cached.top,
        cached.right,
        cached.bottom,
        current.left,
        current.top,
        current.right,
        current.bottom
      ),
      Self::WorkArea { cached, current } => write!(
        formatter,
        "work area ({},{})-({},{}) -> ({},{})-({},{})",
        cached.left,
        cached.top,
        cached.right,
        cached.bottom,
        current.left,
        current.top,
        current.right,
        current.bottom
      ),
    }
  }
}

/// Full identity of one cached snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CacheKey {
  /// Desktop session the snapshot belongs to.
  pub session: SessionId,
  /// Output the snapshot was captured on.
  pub output: OutputId,
  /// Workspace the snapshot shows.
  pub workspace: WorkspaceId,
  /// Layout generation at capture time.
  pub generation: Generation,
}

impl CacheKey {
  /// Key from its four identity parts.
  #[must_use]
  pub const fn new(
    session: SessionId,
    output: OutputId,
    workspace: WorkspaceId,
    generation: Generation,
  ) -> Self {
    Self {
      session,
      output,
      workspace,
      generation,
    }
  }
}

/// Opaque handle to a GPU resource.
///
/// In the real probe this wraps a COM reference to a composition surface
/// or texture. It is meaningless outside the owning device and is never
/// resolved, logged or written anywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuHandle(u64);

impl GpuHandle {
  /// Wraps a raw handle value.
  #[must_use]
  pub const fn new(raw: u64) -> Self {
    Self(raw)
  }

  /// The raw handle value.
  #[must_use]
  pub const fn raw(self) -> u64 {
    self.0
  }
}

/// One snapshot image held in volatile GPU memory.
///
/// The payload is intentionally opaque: a handle and an allocation size.
/// It carries no pixels, no window titles and no application identifiers,
/// has no `Serialize` implementation and is never written to disk.
/// Dropping it models releasing the GPU resource.
#[derive(Debug)]
pub struct Payload {
  handle: GpuHandle,
  bytes: u64,
}

impl Payload {
  /// A payload of `bytes` bytes behind `handle`.
  #[must_use]
  pub const fn new(handle: GpuHandle, bytes: u64) -> Self {
    Self { handle, bytes }
  }

  /// The opaque GPU handle.
  #[must_use]
  pub const fn handle(&self) -> GpuHandle {
    self.handle
  }

  /// Size of the GPU allocation in bytes.
  #[must_use]
  pub const fn bytes(&self) -> u64 {
    self.bytes
  }
}

/// Limits of the snapshot cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheConfig {
  /// Maximum age of a usable snapshot.
  pub max_age: Duration,
  /// Maximum number of retained entries.
  pub max_entries: usize,
  /// Maximum total payload bytes (retained plus in-flight).
  pub max_bytes: u64,
}

impl Default for CacheConfig {
  fn default() -> Self {
    Self {
      max_age: DEFAULT_MAX_AGE,
      max_entries: DEFAULT_MAX_ENTRIES,
      max_bytes: DEFAULT_MAX_BYTES,
    }
  }
}

impl CacheConfig {
  /// Limits from their values.
  #[must_use]
  pub const fn new(
    max_age: Duration,
    max_entries: usize,
    max_bytes: u64,
  ) -> Self {
    Self {
      max_age,
      max_entries,
      max_bytes,
    }
  }

  /// Same limits with another age limit.
  #[must_use]
  pub const fn with_max_age(mut self, max_age: Duration) -> Self {
    self.max_age = max_age;
    self
  }

  /// Checks that the cache can ever retain anything.
  ///
  /// # Errors
  ///
  /// Returns [`CacheError::InvalidConfig`] when `max_entries` or
  /// `max_bytes` is zero.
  pub fn validate(&self) -> Result<(), CacheError> {
    if self.max_entries == 0 {
      return Err(CacheError::InvalidConfig(
        "max_entries must be at least one",
      ));
    }
    if self.max_bytes == 0 {
      return Err(CacheError::InvalidConfig(
        "max_bytes must be at least one",
      ));
    }
    Ok(())
  }
}

/// Why a cache operation was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheError {
  /// The configuration cannot retain anything.
  InvalidConfig(&'static str),
  /// The operation used a key from an older generation.
  StaleGeneration {
    /// Generation carried by the key.
    requested: Generation,
    /// Current generation.
    current: Generation,
  },
  /// A capture for the same key is already in flight.
  AlreadyInFlight(CacheKey),
  /// The payload or reservation does not fit the byte budget.
  BudgetExhausted {
    /// Bytes requested.
    requested: u64,
    /// Bytes still available.
    available: u64,
  },
  /// The ticket id is not in flight.
  UnknownTicket(TicketId),
  /// The capture is not in the phase the operation requires.
  InvalidPhase {
    /// Phase required by the operation.
    expected: CapturePhase,
    /// Phase of the capture.
    actual: CapturePhase,
  },
  /// Capture is blocked (locked desktop, suspend or device loss).
  Blocked,
  /// The cache was shut down.
  Closed,
}

impl fmt::Display for CacheError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::InvalidConfig(reason) => {
        write!(formatter, "invalid cache config: {reason}")
      }
      Self::StaleGeneration { requested, current } => write!(
        formatter,
        "stale generation {requested} (current {current})"
      ),
      Self::AlreadyInFlight(key) => {
        write!(formatter, "capture already in flight for {key:?}")
      }
      Self::BudgetExhausted {
        requested,
        available,
      } => write!(
        formatter,
        "budget exhausted: requested {requested} bytes, {available} available"
      ),
      Self::UnknownTicket(id) => write!(formatter, "unknown ticket {id}"),
      Self::InvalidPhase { expected, actual } => {
        write!(formatter, "capture is {actual}, expected {expected}")
      }
      Self::Blocked => formatter.write_str("capture blocked by desktop state"),
      Self::Closed => formatter.write_str("cache is shut down"),
    }
  }
}

impl Error for CacheError {}

/// Identifier of one in-flight capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TicketId(u64);

impl TicketId {
  /// The raw counter value.
  #[must_use]
  pub const fn value(self) -> u64 {
    self.0
  }
}

impl fmt::Display for TicketId {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "ticket#{}", self.0)
  }
}

/// Lifecycle phase of a capture.
///
/// The phases model the real pipeline: the request is pending, a desktop
/// frame was acquired, the GPU copy is running and finally the payload was
/// inserted into the cache. Cancellation at any phase must release the
/// capture exactly once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum CapturePhase {
  /// Requested, no frame acquired yet.
  #[default]
  Pending,
  /// A desktop frame is held.
  Acquired,
  /// The GPU copy into the private resource is running.
  Copying,
  /// The payload was inserted into the cache.
  Inserted,
}

impl fmt::Display for CapturePhase {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    let name = match self {
      Self::Pending => "pending",
      Self::Acquired => "acquired",
      Self::Copying => "copying",
      Self::Inserted => "inserted",
    };
    formatter.write_str(name)
  }
}

/// Handle of one in-flight capture.
///
/// The cache is authoritative about the lifecycle: releasing the same
/// ticket twice is detected and refused.
#[derive(Debug, PartialEq, Eq)]
pub struct CaptureTicket {
  id: TicketId,
  key: CacheKey,
  layout: SnapshotLayout,
  requested_at: Timestamp,
}

impl CaptureTicket {
  /// Unique id of the capture.
  #[must_use]
  pub const fn id(&self) -> TicketId {
    self.id
  }

  /// Key the capture will fill.
  #[must_use]
  pub const fn key(&self) -> CacheKey {
    self.key
  }

  /// Layout the capture was started with.
  #[must_use]
  pub const fn layout(&self) -> SnapshotLayout {
    self.layout
  }

  /// When the capture was requested.
  #[must_use]
  pub const fn requested_at(&self) -> Timestamp {
    self.requested_at
  }
}

/// One entry removed from the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Eviction {
  /// Key of the removed entry.
  pub key: CacheKey,
  /// Payload bytes released.
  pub bytes: u64,
}

/// A successful lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
  /// Key of the entry.
  pub key: CacheKey,
  /// Time since the snapshot was captured.
  pub age: Duration,
  /// Payload bytes of the entry.
  pub bytes: u64,
}

/// Why a lookup did not produce an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MissReason {
  /// No entry for the key.
  Empty,
  /// The entry is older than the age limit.
  Expired,
  /// The layout no longer matches the desktop.
  LayoutChanged,
  /// The key belongs to an older generation.
  Invalidated,
  /// The cache was shut down.
  Closed,
}

impl fmt::Display for MissReason {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    let name = match self {
      Self::Empty => "empty",
      Self::Expired => "expired",
      Self::LayoutChanged => "layout_changed",
      Self::Invalidated => "invalidated",
      Self::Closed => "closed",
    };
    formatter.write_str(name)
  }
}

/// A failed lookup with the evidence for the miss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Miss {
  /// Coarse reason.
  pub reason: MissReason,
  /// Age of the entry at the lookup, when one was found.
  pub age: Option<Duration>,
  /// Layout field that no longer matched, when `reason` is
  /// [`MissReason::LayoutChanged`].
  pub mismatch: Option<LayoutMismatch>,
}

/// Result of a lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
  /// The entry is usable.
  Hit(Hit),
  /// No usable entry.
  Miss(Miss),
}

/// Result of releasing a capture ticket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureOutcome {
  /// The payload was inserted.
  Inserted {
    /// Key of the new entry.
    key: CacheKey,
    /// Payload bytes inserted.
    bytes: u64,
    /// Entries evicted to make room.
    evicted: Vec<Eviction>,
  },
  /// The reply arrived after an invalidation and was discarded.
  RejectedStale {
    /// Generation of the capture.
    requested: Generation,
    /// Current generation.
    current: Generation,
  },
  /// The payload does not fit the budget.
  RejectedBudget {
    /// Bytes needed.
    needed: u64,
    /// Bytes available.
    available: u64,
  },
  /// The reply arrived in the wrong capture phase.
  WrongPhase {
    /// Phase the capture was in.
    actual: CapturePhase,
    /// Phase a reply requires.
    expected: CapturePhase,
  },
  /// The ticket was already released.
  DuplicateRelease {
    /// Id of the ticket.
    id: TicketId,
  },
  /// The capture was cancelled.
  Cancelled {
    /// Id of the ticket.
    id: TicketId,
    /// Phase it was cancelled in.
    phase: CapturePhase,
  },
  /// The ticket id is unknown (never issued or forgotten).
  UnknownTicket {
    /// Id of the ticket.
    id: TicketId,
  },
}

/// Summary of one invalidation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalidation {
  /// Generation after the event.
  pub generation: Generation,
  /// Retained entries dropped.
  pub dropped_entries: usize,
  /// In-flight captures newly marked for cancellation.
  pub cancelled_captures: usize,
}

/// Desktop event that makes earlier snapshots unusable.
///
/// Every variant bumps the generation; the variants exist so call sites
/// must state which event they are reporting and so the probe log can name
/// it. Events with a known subject carry its identity, but the
/// invalidation itself is deliberately global (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InvalidationEvent {
  /// A window appeared in `workspace`.
  WindowAdded {
    /// Affected workspace.
    workspace: WorkspaceId,
  },
  /// A window disappeared from `workspace`.
  WindowRemoved {
    /// Affected workspace.
    workspace: WorkspaceId,
  },
  /// A window moved within `workspace`.
  WindowMoved {
    /// Affected workspace.
    workspace: WorkspaceId,
  },
  /// A window resized in `workspace`.
  WindowResized {
    /// Affected workspace.
    workspace: WorkspaceId,
  },
  /// The stacking order changed.
  StackingChanged {
    /// Affected workspace.
    workspace: WorkspaceId,
  },
  /// The workspace was recreated (config reload, monitor change, ...).
  WorkspaceRecreated {
    /// Affected workspace.
    workspace: WorkspaceId,
  },
  /// The output geometry or mode changed.
  MonitorChanged {
    /// Affected output.
    output: OutputId,
  },
  /// The desktop background changed.
  BackgroundChanged,
  /// The desktop was locked or the secure desktop appeared.
  Locked,
  /// Another session became active.
  SessionSwitched {
    /// Session that became active.
    session: SessionId,
  },
  /// The machine suspended.
  Suspended,
  /// The GPU device was lost.
  DeviceLost,
  /// The window manager is shutting down.
  Shutdown,
}

impl InvalidationEvent {
  /// Whether captures must stay blocked until [`SnapshotCache::resume`].
  #[must_use]
  const fn blocks_capture(self) -> bool {
    matches!(self, Self::Locked | Self::Suspended | Self::DeviceLost)
  }

  /// Whether this event shuts the cache down for good.
  #[must_use]
  const fn is_shutdown(self) -> bool {
    matches!(self, Self::Shutdown)
  }
}

/// Counters and samples of one cache.
#[derive(Clone, Debug, Default)]
pub struct CacheStats {
  /// Usable lookups.
  pub hits: u64,
  /// Unusable lookups.
  pub misses: u64,
  /// Misses per reason.
  pub misses_by_reason: BTreeMap<MissReason, u64>,
  /// Age of every hit.
  pub hit_ages: Vec<Duration>,
  /// Entries evicted for the budget (LRU or replaced).
  pub evictions: u64,
  /// Payload bytes of evicted entries.
  pub evicted_bytes: u64,
  /// Entries dropped by invalidation.
  pub invalidated_entries: u64,
  /// Captures started.
  pub captures_started: u64,
  /// Captures whose payload was inserted.
  pub captures_inserted: u64,
  /// Captures cancelled, explicitly or by invalidation.
  pub cancellations: u64,
  /// Cancellations per phase.
  pub cancellations_by_phase: BTreeMap<CapturePhase, u64>,
  /// Late replies rejected by generation.
  pub stale_rejections: u64,
  /// Payloads rejected by the byte budget.
  pub budget_rejections: u64,
  /// Replies arriving in the wrong phase.
  pub wrong_phase_rejections: u64,
  /// Second releases of one ticket.
  pub duplicate_releases: u64,
  /// Time from capture request to first usable image (zero for hits).
  pub grab_latencies: Vec<Duration>,
  /// Highest retained allocation observed.
  pub peak_retained_bytes: u64,
  /// Highest in-flight allocation observed.
  pub peak_transient_bytes: u64,
  /// Highest retained plus in-flight allocation observed.
  pub peak_total_bytes: u64,
}

impl CacheStats {
  /// Lookups that produced a decision (hits plus misses).
  #[must_use]
  pub fn eligible_switches(&self) -> u64 {
    self.hits.saturating_add(self.misses)
  }

  /// Hits divided by eligible lookups, when there was at least one.
  #[must_use]
  pub fn hit_rate(&self) -> Option<f64> {
    let total = self.eligible_switches();
    (total > 0).then(|| self.hits as f64 / total as f64)
  }
}

/// Snapshot cache with a fixed byte and entry budget.
#[derive(Debug)]
pub struct SnapshotCache {
  config: CacheConfig,
  generation: Generation,
  entries: Vec<Entry>,
  in_flight: Vec<InFlight>,
  released: BTreeSet<TicketId>,
  stats: CacheStats,
  use_counter: u64,
  next_ticket: u64,
  blocked: bool,
  closed: bool,
}

/// One retained snapshot.
#[derive(Debug)]
struct Entry {
  key: CacheKey,
  layout: SnapshotLayout,
  payload: Payload,
  captured_at: Timestamp,
  last_used: u64,
  pins: u32,
}

impl Entry {
  /// Whether a user of the entry prevents its eviction.
  fn pinned(&self) -> bool {
    self.pins > 0
  }
}

/// One capture that owns a transient buffer.
#[derive(Debug)]
struct InFlight {
  ticket_id: TicketId,
  key: CacheKey,
  layout: SnapshotLayout,
  reserved_bytes: u64,
  requested_at: Timestamp,
  phase: CapturePhase,
  cancel_requested: bool,
}

/// Shortfall between a requested allocation and the byte budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BudgetShortfall {
  requested: u64,
  available: u64,
}

impl SnapshotCache {
  /// Creates an empty cache.
  ///
  /// # Errors
  ///
  /// Returns [`CacheError::InvalidConfig`] when the configuration cannot
  /// retain anything.
  pub fn new(config: CacheConfig) -> Result<Self, CacheError> {
    config.validate()?;

    Ok(Self {
      config,
      generation: Generation::ZERO,
      entries: Vec::new(),
      in_flight: Vec::new(),
      released: BTreeSet::new(),
      stats: CacheStats::default(),
      use_counter: 0,
      next_ticket: 0,
      blocked: false,
      closed: false,
    })
  }

  /// The configured limits.
  #[must_use]
  pub const fn config(&self) -> CacheConfig {
    self.config
  }

  /// The current generation.
  #[must_use]
  pub const fn generation(&self) -> Generation {
    self.generation
  }

  /// A key for the current generation.
  #[must_use]
  pub const fn key(
    &self,
    session: SessionId,
    output: OutputId,
    workspace: WorkspaceId,
  ) -> CacheKey {
    CacheKey::new(session, output, workspace, self.generation)
  }

  /// Number of retained entries.
  #[must_use]
  pub fn len(&self) -> usize {
    self.entries.len()
  }

  /// Whether no entry is retained.
  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  /// Number of entries currently pinned by a user.
  #[must_use]
  pub fn pinned_entries(&self) -> usize {
    self.entries.iter().filter(|entry| entry.pinned()).count()
  }

  /// Retained payload bytes of cached entries.
  #[must_use]
  pub fn retained_bytes(&self) -> u64 {
    self.entries.iter().fold(0_u64, |total, entry| {
      total.saturating_add(entry.payload.bytes())
    })
  }

  /// Transient payload bytes reserved by in-flight captures.
  ///
  /// Reported separately from [`Self::retained_bytes`]: these buffers are
  /// pinned, live only until the capture is released and are never part of
  /// the retained allocation.
  #[must_use]
  pub fn transient_bytes(&self) -> u64 {
    self.in_flight.iter().fold(0_u64, |total, capture| {
      total.saturating_add(capture.reserved_bytes)
    })
  }

  /// Number of captures in flight, including ones awaiting a late reply
  /// after cancellation was requested.
  #[must_use]
  pub fn in_flight_captures(&self) -> usize {
    self.in_flight.len()
  }

  /// Total payload bytes (retained plus transient).
  #[must_use]
  pub fn total_bytes(&self) -> u64 {
    self.retained_bytes().saturating_add(self.transient_bytes())
  }

  /// Bytes of the budget still unused.
  #[must_use]
  pub fn available_bytes(&self) -> u64 {
    self.config.max_bytes.saturating_sub(self.total_bytes())
  }

  /// Counters and samples collected so far.
  #[must_use]
  pub const fn stats(&self) -> &CacheStats {
    &self.stats
  }

  /// Whether capture is blocked by a locked desktop, suspend or device
  /// loss.
  #[must_use]
  pub const fn is_blocked(&self) -> bool {
    self.blocked
  }

  /// Whether the cache was shut down.
  #[must_use]
  pub const fn is_closed(&self) -> bool {
    self.closed
  }

  /// Looks up a snapshot and revalidates it against the current desktop.
  ///
  /// Expired, stale-layout and old-generation entries are removed.
  pub fn lookup(
    &mut self,
    key: &CacheKey,
    layout: &SnapshotLayout,
    clock: &dyn Clock,
  ) -> Lookup {
    if self.closed {
      return self.miss(MissReason::Closed, None, None);
    }
    if key.generation != self.generation {
      return self.miss(MissReason::Invalidated, None, None);
    }
    let now = clock.now();
    let Some(index) =
      self.entries.iter().position(|entry| entry.key == *key)
    else {
      return self.miss(MissReason::Empty, None, None);
    };

    let age = now.duration_since(self.entries[index].captured_at);
    let mismatch = self.entries[index].layout.revalidate(layout).err();

    if let Some(mismatch) = mismatch {
      let _ = self.remove_entry_at(index);
      return self.miss(
        MissReason::LayoutChanged,
        Some(age),
        Some(mismatch),
      );
    }
    if age > self.config.max_age {
      let _ = self.remove_entry_at(index);
      return self.miss(MissReason::Expired, Some(age), None);
    }

    self.use_counter = self.use_counter.wrapping_add(1);
    let entry = &mut self.entries[index];
    entry.last_used = self.use_counter;
    let hit = Hit {
      key: entry.key,
      age,
      bytes: entry.payload.bytes(),
    };

    self.stats.hits = self.stats.hits.saturating_add(1);
    self.stats.hit_ages.push(age);
    self.stats.grab_latencies.push(Duration::ZERO);

    Lookup::Hit(hit)
  }

  /// Records one miss and returns it.
  fn miss(
    &mut self,
    reason: MissReason,
    age: Option<Duration>,
    mismatch: Option<LayoutMismatch>,
  ) -> Lookup {
    self.stats.misses = self.stats.misses.saturating_add(1);
    let count = self.stats.misses_by_reason.entry(reason).or_insert(0);
    *count = count.saturating_add(1);

    Lookup::Miss(Miss {
      reason,
      age,
      mismatch,
    })
  }

  /// Prevents eviction of an entry while it is in use.
  ///
  /// Returns `false` when no such entry exists.
  pub fn pin(&mut self, key: &CacheKey) -> bool {
    match self.entries.iter_mut().find(|entry| entry.key == *key) {
      Some(entry) => {
        entry.pins = entry.pins.saturating_add(1);
        true
      }
      None => false,
    }
  }

  /// Releases one pin taken with [`Self::pin`].
  ///
  /// Returns `false` when no such entry exists or it was not pinned.
  pub fn unpin(&mut self, key: &CacheKey) -> bool {
    match self.entries.iter_mut().find(|entry| entry.key == *key) {
      Some(entry) if entry.pins > 0 => {
        entry.pins -= 1;
        true
      }
      _ => false,
    }
  }

  /// Starts a capture, reserving its transient buffer.
  ///
  /// Unpinned entries are evicted when the reservation would otherwise
  /// exceed the byte budget. The capture is pinned until it is released.
  ///
  /// # Errors
  ///
  /// Returns [`CacheError::Closed`] after shutdown,
  /// [`CacheError::Blocked`] while the desktop is locked, suspended or
  /// the device is lost, [`CacheError::StaleGeneration`] for a key of an
  /// older generation, [`CacheError::AlreadyInFlight`] for a second
  /// capture of the same key and [`CacheError::BudgetExhausted`] when
  /// the reservation cannot fit.
  pub fn begin_capture(
    &mut self,
    key: CacheKey,
    layout: SnapshotLayout,
    reserved_bytes: u64,
    clock: &dyn Clock,
  ) -> Result<CaptureTicket, CacheError> {
    if self.closed {
      return Err(CacheError::Closed);
    }
    if self.blocked {
      return Err(CacheError::Blocked);
    }
    if key.generation != self.generation {
      return Err(CacheError::StaleGeneration {
        requested: key.generation,
        current: self.generation,
      });
    }
    if self.in_flight.iter().any(|capture| capture.key == key) {
      return Err(CacheError::AlreadyInFlight(key));
    }

    self
      .make_room_for_capture(reserved_bytes)
      .inspect_err(|_| {
        self.stats.budget_rejections =
          self.stats.budget_rejections.saturating_add(1);
      })?;

    let id = TicketId(self.next_ticket);
    self.next_ticket = self.next_ticket.wrapping_add(1);
    let requested_at = clock.now();
    let ticket = CaptureTicket {
      id,
      key,
      layout,
      requested_at,
    };

    self.in_flight.push(InFlight {
      ticket_id: id,
      key,
      layout,
      reserved_bytes,
      requested_at,
      phase: CapturePhase::Pending,
      cancel_requested: false,
    });
    self.stats.captures_started =
      self.stats.captures_started.saturating_add(1);
    self.record_peaks();

    Ok(ticket)
  }

  /// Marks the desktop frame of a capture as acquired.
  ///
  /// # Errors
  ///
  /// Returns [`CacheError::UnknownTicket`] for an unknown ticket,
  /// [`CacheError::StaleGeneration`] for a capture invalidated in the
  /// meantime and [`CacheError::InvalidPhase`] when the capture is not
  /// pending.
  pub fn mark_acquired(
    &mut self,
    ticket: &CaptureTicket,
  ) -> Result<(), CacheError> {
    let capture = self.in_flight_mut(ticket)?;
    if capture.phase != CapturePhase::Pending {
      return Err(CacheError::InvalidPhase {
        expected: CapturePhase::Pending,
        actual: capture.phase,
      });
    }
    capture.phase = CapturePhase::Acquired;
    Ok(())
  }

  /// Marks the GPU copy of a capture as started.
  ///
  /// # Errors
  ///
  /// Returns [`CacheError::UnknownTicket`] for an unknown ticket,
  /// [`CacheError::StaleGeneration`] for a capture invalidated in the
  /// meantime and [`CacheError::InvalidPhase`] when the frame was not
  /// acquired first.
  pub fn mark_copying(
    &mut self,
    ticket: &CaptureTicket,
  ) -> Result<(), CacheError> {
    let capture = self.in_flight_mut(ticket)?;
    if capture.phase != CapturePhase::Acquired {
      return Err(CacheError::InvalidPhase {
        expected: CapturePhase::Acquired,
        actual: capture.phase,
      });
    }
    capture.phase = CapturePhase::Copying;
    Ok(())
  }

  /// Borrows a live capture, refusing invalidated ones.
  fn in_flight_mut(
    &mut self,
    ticket: &CaptureTicket,
  ) -> Result<&mut InFlight, CacheError> {
    let generation = self.generation;
    let capture = self
      .in_flight
      .iter_mut()
      .find(|capture| capture.ticket_id == ticket.id)
      .ok_or(CacheError::UnknownTicket(ticket.id))?;

    if capture.cancel_requested {
      return Err(CacheError::StaleGeneration {
        requested: capture.key.generation,
        current: generation,
      });
    }
    Ok(capture)
  }

  /// Delivers the payload of a capture.
  ///
  /// The ticket is consumed even when the payload is rejected, so a
  /// capture can never leak its pin. A late reply after an invalidation
  /// is rejected by generation, regardless of how fresh it looks.
  pub fn finish_capture(
    &mut self,
    ticket: &CaptureTicket,
    payload: Payload,
    clock: &dyn Clock,
  ) -> CaptureOutcome {
    let Some(index) = self
      .in_flight
      .iter()
      .position(|capture| capture.ticket_id == ticket.id)
    else {
      if self.released.contains(&ticket.id) {
        self.stats.duplicate_releases =
          self.stats.duplicate_releases.saturating_add(1);
        return CaptureOutcome::DuplicateRelease { id: ticket.id };
      }
      return CaptureOutcome::UnknownTicket { id: ticket.id };
    };

    let capture = self.in_flight.remove(index);
    self.remember_release(capture.ticket_id);

    if capture.cancel_requested
      || capture.key.generation != self.generation
    {
      self.stats.stale_rejections =
        self.stats.stale_rejections.saturating_add(1);
      return CaptureOutcome::RejectedStale {
        requested: capture.key.generation,
        current: self.generation,
      };
    }
    if capture.phase != CapturePhase::Copying {
      self.stats.wrong_phase_rejections =
        self.stats.wrong_phase_rejections.saturating_add(1);
      return CaptureOutcome::WrongPhase {
        actual: capture.phase,
        expected: CapturePhase::Copying,
      };
    }

    let now = clock.now();
    let bytes = payload.bytes();
    match self.try_insert(capture.key, capture.layout, payload, now) {
      Ok(evicted) => {
        self.stats.captures_inserted =
          self.stats.captures_inserted.saturating_add(1);
        self
          .stats
          .grab_latencies
          .push(now.duration_since(capture.requested_at));
        self.record_peaks();
        CaptureOutcome::Inserted {
          key: capture.key,
          bytes,
          evicted,
        }
      }
      Err(BudgetShortfall {
        requested,
        available,
      }) => {
        self.stats.budget_rejections =
          self.stats.budget_rejections.saturating_add(1);
        self.record_peaks();
        CaptureOutcome::RejectedBudget {
          needed: requested,
          available,
        }
      }
    }
  }

  /// Cancels a capture and releases its transient buffer.
  ///
  /// Cancelling an already released ticket is reported as
  /// [`CaptureOutcome::DuplicateRelease`] and never releases twice.
  pub fn cancel_capture(
    &mut self,
    ticket: &CaptureTicket,
  ) -> CaptureOutcome {
    let Some(index) = self
      .in_flight
      .iter()
      .position(|capture| capture.ticket_id == ticket.id)
    else {
      if self.released.contains(&ticket.id) {
        self.stats.duplicate_releases =
          self.stats.duplicate_releases.saturating_add(1);
        return CaptureOutcome::DuplicateRelease { id: ticket.id };
      }
      return CaptureOutcome::UnknownTicket { id: ticket.id };
    };

    let capture = self.in_flight.remove(index);
    self.remember_release(capture.ticket_id);
    if !capture.cancel_requested {
      self.stats.cancellations =
        self.stats.cancellations.saturating_add(1);
      let count = self
        .stats
        .cancellations_by_phase
        .entry(capture.phase)
        .or_insert(0);
      *count = count.saturating_add(1);
    }
    self.record_peaks();

    CaptureOutcome::Cancelled {
      id: capture.ticket_id,
      phase: capture.phase,
    }
  }

  /// Invalidates every entry and capture of an earlier generation.
  ///
  /// In-flight captures are marked for cancellation and their transient
  /// buffers are released immediately; a late reply is still matched and
  /// rejected by generation. Lock, suspend and device loss block new
  /// captures until [`Self::resume`]; shutdown closes the cache for good.
  pub fn invalidate(&mut self, event: InvalidationEvent) -> Invalidation {
    let dropped_entries = self.entries.len();
    self.entries.clear();
    self.stats.invalidated_entries = self
      .stats
      .invalidated_entries
      .saturating_add(dropped_entries as u64);

    let mut cancelled_captures = 0;
    for capture in &mut self.in_flight {
      if capture.cancel_requested {
        continue;
      }
      capture.cancel_requested = true;
      capture.reserved_bytes = 0;
      cancelled_captures += 1;
      self.stats.cancellations =
        self.stats.cancellations.saturating_add(1);
      let count = self
        .stats
        .cancellations_by_phase
        .entry(capture.phase)
        .or_insert(0);
      *count = count.saturating_add(1);
    }

    self.generation = self.generation.next();

    if event.blocks_capture() {
      self.blocked = true;
    }
    if event.is_shutdown() {
      self.closed = true;
      self.blocked = true;
    }

    self.record_peaks();

    Invalidation {
      generation: self.generation,
      dropped_entries,
      cancelled_captures,
    }
  }

  /// Allows captures again after unlock, resume or device recovery.
  ///
  /// Has no effect after shutdown.
  pub fn resume(&mut self) {
    if !self.closed {
      self.blocked = false;
    }
  }

  /// Remembers a released ticket id, keeping the history bounded.
  fn remember_release(&mut self, id: TicketId) {
    self.released.insert(id);
    while self.released.len() > RELEASED_HISTORY {
      let Some(oldest) = self.released.iter().next().copied() else {
        break;
      };
      self.released.remove(&oldest);
    }
  }

  /// Evicts unpinned entries until `reserved` bytes fit the byte budget.
  fn make_room_for_capture(
    &mut self,
    reserved: u64,
  ) -> Result<(), CacheError> {
    let limit = self.config.max_bytes;
    if reserved > limit {
      return Err(CacheError::BudgetExhausted {
        requested: reserved,
        available: limit,
      });
    }

    loop {
      let used =
        self.retained_bytes().saturating_add(self.transient_bytes());
      if used.saturating_add(reserved) <= limit {
        return Ok(());
      }
      let Some(index) = self.lru_unpinned_index() else {
        return Err(CacheError::BudgetExhausted {
          requested: reserved,
          available: limit.saturating_sub(used),
        });
      };
      let _ = self.evict(index);
    }
  }

  /// Inserts a payload, evicting unpinned entries as needed.
  fn try_insert(
    &mut self,
    key: CacheKey,
    layout: SnapshotLayout,
    payload: Payload,
    captured_at: Timestamp,
  ) -> Result<Vec<Eviction>, BudgetShortfall> {
    let bytes = payload.bytes();
    let limit = self.config.max_bytes;
    if bytes > limit {
      return Err(BudgetShortfall {
        requested: bytes,
        available: limit,
      });
    }

    let mut evicted = Vec::new();

    if let Some(index) =
      self.entries.iter().position(|entry| entry.key == key)
    {
      if self.entries[index].pinned() {
        let retained_without_old = self
          .retained_bytes()
          .saturating_sub(self.entries[index].payload.bytes());
        return Err(BudgetShortfall {
          requested: bytes,
          available: limit
            .saturating_sub(retained_without_old)
            .saturating_sub(self.transient_bytes()),
        });
      }
      evicted.push(self.evict(index));
    }

    loop {
      let retained = self.retained_bytes();
      let transient = self.transient_bytes();
      let over_entries = self.entries.len() >= self.config.max_entries;
      let over_bytes =
        retained.saturating_add(transient).saturating_add(bytes) > limit;
      if !over_entries && !over_bytes {
        break;
      }
      let Some(index) = self.lru_unpinned_index() else {
        return Err(BudgetShortfall {
          requested: bytes,
          available: limit
            .saturating_sub(retained)
            .saturating_sub(transient),
        });
      };
      evicted.push(self.evict(index));
    }

    self.use_counter = self.use_counter.wrapping_add(1);
    self.entries.push(Entry {
      key,
      layout,
      payload,
      captured_at,
      last_used: self.use_counter,
      pins: 0,
    });

    Ok(evicted)
  }

  /// Index of the least recently used unpinned entry.
  fn lru_unpinned_index(&self) -> Option<usize> {
    self
      .entries
      .iter()
      .enumerate()
      .filter(|(_, entry)| !entry.pinned())
      .min_by_key(|(_, entry)| entry.last_used)
      .map(|(index, _)| index)
  }

  /// Removes the entry at `index` and counts it as a budget eviction.
  fn evict(&mut self, index: usize) -> Eviction {
    let eviction = self.remove_entry_at(index);
    self.stats.evictions = self.stats.evictions.saturating_add(1);
    self.stats.evicted_bytes =
      self.stats.evicted_bytes.saturating_add(eviction.bytes);
    eviction
  }

  /// Removes the entry at `index` without counting an eviction.
  fn remove_entry_at(&mut self, index: usize) -> Eviction {
    let entry = self.entries.remove(index);
    Eviction {
      key: entry.key,
      bytes: entry.payload.bytes(),
    }
  }

  /// Updates the peak allocation counters.
  fn record_peaks(&mut self) {
    let retained = self.retained_bytes();
    let transient = self.transient_bytes();
    let stats = &mut self.stats;
    stats.peak_retained_bytes = stats.peak_retained_bytes.max(retained);
    stats.peak_transient_bytes = stats.peak_transient_bytes.max(transient);
    stats.peak_total_bytes = stats
      .peak_total_bytes
      .max(retained.saturating_add(transient));
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const SECOND: Duration = Duration::from_secs(1);

  /// A cache with explicit limits.
  fn cache(
    max_age: Duration,
    max_entries: usize,
    max_bytes: u64,
  ) -> SnapshotCache {
    SnapshotCache::new(CacheConfig::new(max_age, max_entries, max_bytes))
      .unwrap()
  }

  /// A small layout.
  fn layout(width: u32, height: u32) -> SnapshotLayout {
    SnapshotLayout::new(PixelSize::new(width, height), 96)
  }

  /// A key in the current generation for `workspace`.
  fn key(cache: &SnapshotCache, workspace: u64) -> CacheKey {
    cache.key(
      SessionId::new(1),
      OutputId::new(1),
      WorkspaceId::from_u128(u128::from(workspace)),
    )
  }

  /// A payload of `bytes` bytes.
  fn payload(bytes: u64) -> Payload {
    Payload::new(GpuHandle::new(bytes), bytes)
  }

  /// Runs a capture through every phase and inserts it.
  fn insert(
    cache: &mut SnapshotCache,
    clock: &FakeClock,
    key: CacheKey,
    layout: SnapshotLayout,
    bytes: u64,
  ) -> CaptureOutcome {
    let ticket = cache.begin_capture(key, layout, bytes, clock).unwrap();
    cache.mark_acquired(&ticket).unwrap();
    cache.mark_copying(&ticket).unwrap();
    cache.finish_capture(&ticket, payload(bytes), clock)
  }

  /// Asserts that a lookup missed for `reason`.
  fn assert_miss(lookup: Lookup, reason: MissReason) {
    match lookup {
      Lookup::Miss(miss) => assert_eq!(miss.reason, reason),
      Lookup::Hit(hit) => {
        panic!("expected {reason} miss, got hit {hit:?}")
      }
    }
  }

  #[test]
  fn workspace_id_displays_thirty_two_hex_digits() {
    let id = WorkspaceId::from_u128(0x1234_5678_9abc_def0);
    assert_eq!(id.to_string(), "0000000000000000123456789abcdef0");
    assert_eq!(id.to_u128(), 0x1234_5678_9abc_def0);
    assert_eq!(format!("{id:?}"), format!("WorkspaceId({id})"));
  }

  #[test]
  fn key_distinguishes_session_output_workspace_and_generation() {
    let mut cache = cache(SECOND, 3, 1 << 20);
    let clock = FakeClock::new();
    let session = SessionId::new(1);
    let output = OutputId::new(1);
    let workspace = WorkspaceId::from_u128(1);
    let key = cache.key(session, output, workspace);

    insert(&mut cache, &clock, key, layout(10, 10), 100);

    let other_session = CacheKey::new(
      SessionId::new(2),
      output,
      workspace,
      cache.generation(),
    );
    let other_output = CacheKey::new(
      session,
      OutputId::new(2),
      workspace,
      cache.generation(),
    );
    let other_workspace = CacheKey::new(
      session,
      output,
      WorkspaceId::from_u128(2),
      cache.generation(),
    );

    for other in [other_session, other_output, other_workspace] {
      assert_miss(
        cache.lookup(&other, &layout(10, 10), &clock),
        MissReason::Empty,
      );
    }

    // An older generation is rejected as invalidated, not as empty.
    cache.invalidate(InvalidationEvent::BackgroundChanged);
    assert_miss(
      cache.lookup(&key, &layout(10, 10), &clock),
      MissReason::Invalidated,
    );
  }

  #[test]
  fn age_limits_endpoint_is_eligible_and_one_tick_over_expires() {
    for limit in [
      Duration::from_millis(500),
      Duration::from_secs(2),
      Duration::from_secs(10),
    ] {
      let mut cache = cache(limit, 3, 1 << 20);
      let clock = FakeClock::new();
      let key = key(&cache, 1);
      insert(&mut cache, &clock, key, layout(10, 10), 100);

      clock.set(limit);
      match cache.lookup(&key, &layout(10, 10), &clock) {
        Lookup::Hit(hit) => assert_eq!(hit.age, limit),
        Lookup::Miss(miss) => {
          panic!("age {limit:?} must be eligible: {miss:?}")
        }
      }

      clock.set(limit + Duration::from_nanos(1));
      match cache.lookup(&key, &layout(10, 10), &clock) {
        Lookup::Miss(miss) => {
          assert_eq!(miss.reason, MissReason::Expired);
          assert_eq!(miss.age, Some(limit + Duration::from_nanos(1)));
        }
        Lookup::Hit(hit) => {
          panic!("age over {limit:?} must expire: {hit:?}")
        }
      }
      assert!(cache.is_empty());
    }
  }

  #[test]
  fn age_is_measured_from_capture_time() {
    let mut cache = cache(SECOND, 3, 1 << 20);
    let clock = FakeClock::new();
    let key = key(&cache, 1);

    clock.advance(Duration::from_millis(300));
    insert(&mut cache, &clock, key, layout(10, 10), 100);
    clock.advance(Duration::from_millis(700));

    match cache.lookup(&key, &layout(10, 10), &clock) {
      Lookup::Hit(hit) => {
        assert_eq!(hit.age, Duration::from_millis(700));
      }
      Lookup::Miss(miss) => panic!("expected hit: {miss:?}"),
    }
  }

  #[test]
  fn byte_budget_exactly_at_limit_fits_and_one_byte_over_is_rejected() {
    let clock = FakeClock::new();
    let mut cache = cache(SECOND, 3, 100);
    let first = key(&cache, 1);

    // A reservation of exactly the budget fits.
    let ticket = cache
      .begin_capture(first, layout(1, 1), 100, &clock)
      .unwrap();
    // One more byte does not.
    let second = key(&cache, 2);
    assert_eq!(
      cache.begin_capture(second, layout(1, 1), 1, &clock),
      Err(CacheError::BudgetExhausted {
        requested: 1,
        available: 0,
      })
    );

    cache.mark_acquired(&ticket).unwrap();
    cache.mark_copying(&ticket).unwrap();
    // The payload of exactly the budget is inserted.
    assert!(matches!(
      cache.finish_capture(&ticket, payload(100), &clock),
      CaptureOutcome::Inserted { .. }
    ));
    assert_eq!(cache.retained_bytes(), 100);
    assert_eq!(cache.transient_bytes(), 0);

    // A payload one byte over the budget can never be inserted.
    let oversized = key(&cache, 3);
    let ticket = cache
      .begin_capture(oversized, layout(1, 1), 0, &clock)
      .unwrap();
    cache.mark_acquired(&ticket).unwrap();
    cache.mark_copying(&ticket).unwrap();
    assert_eq!(
      cache.finish_capture(&ticket, payload(101), &clock),
      CaptureOutcome::RejectedBudget {
        needed: 101,
        available: 100,
      }
    );
    assert_eq!(cache.stats().budget_rejections, 2);
  }

  #[test]
  fn lru_eviction_order_is_least_recently_used_first() {
    let mut cache = cache(SECOND, 2, 1 << 20);
    let clock = FakeClock::new();
    let a = key(&cache, 1);
    let b = key(&cache, 2);
    let c = key(&cache, 3);
    let d = key(&cache, 4);

    insert(&mut cache, &clock, a, layout(1, 1), 10);
    insert(&mut cache, &clock, b, layout(1, 1), 10);
    // Touch A so B becomes the LRU entry.
    assert!(matches!(
      cache.lookup(&a, &layout(1, 1), &clock),
      Lookup::Hit(_)
    ));

    insert(&mut cache, &clock, c, layout(1, 1), 10);
    assert_miss(
      cache.lookup(&b, &layout(1, 1), &clock),
      MissReason::Empty,
    );

    // A was used before C was inserted, so A is now the LRU entry.
    let outcome = insert(&mut cache, &clock, d, layout(1, 1), 10);
    match outcome {
      CaptureOutcome::Inserted { evicted, .. } => {
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].key, a);
      }
      other => panic!("expected insert, got {other:?}"),
    }
    assert_miss(
      cache.lookup(&a, &layout(1, 1), &clock),
      MissReason::Empty,
    );
  }

  #[test]
  fn pinning_blocks_eviction_until_released() {
    let mut cache = cache(SECOND, 1, 1 << 20);
    let clock = FakeClock::new();
    let a = key(&cache, 1);
    insert(&mut cache, &clock, a, layout(1, 1), 10);
    assert!(cache.pin(&a));
    assert_eq!(cache.pinned_entries(), 1);

    // The only slot is pinned: a second entry cannot be inserted.
    let b = key(&cache, 2);
    let outcome = insert(&mut cache, &clock, b, layout(1, 1), 10);
    assert!(matches!(outcome, CaptureOutcome::RejectedBudget { .. }));
    assert_eq!(cache.len(), 1);

    assert!(cache.unpin(&a));
    assert!(!cache.unpin(&a));
    let outcome = insert(&mut cache, &clock, b, layout(1, 1), 10);
    assert!(matches!(outcome, CaptureOutcome::Inserted { .. }));
    assert_eq!(cache.len(), 1);
  }

  #[test]
  fn late_reply_after_invalidation_is_rejected_by_generation() {
    let mut cache = cache(SECOND, 3, 1 << 20);
    let clock = FakeClock::new();
    let workspace = WorkspaceId::from_u128(1);
    let key = key(&cache, 1);
    let ticket = cache
      .begin_capture(key, layout(10, 10), 100, &clock)
      .unwrap();
    cache.mark_acquired(&ticket).unwrap();
    cache.mark_copying(&ticket).unwrap();

    clock.advance(Duration::from_millis(10));
    let invalidation =
      cache.invalidate(InvalidationEvent::WindowMoved { workspace });
    assert_eq!(invalidation.dropped_entries, 0);
    assert_eq!(invalidation.cancelled_captures, 1);

    clock.advance(Duration::from_millis(10));
    // The reply is only 10 ms old, but it belongs to the old generation.
    assert_eq!(
      cache.finish_capture(&ticket, payload(100), &clock),
      CaptureOutcome::RejectedStale {
        requested: Generation::ZERO,
        current: invalidation.generation,
      }
    );
    assert_eq!(cache.stats().stale_rejections, 1);
    assert!(cache.is_empty());
    assert_eq!(cache.transient_bytes(), 0);
  }

  #[test]
  fn duplicate_release_of_a_capture_ticket_is_refused() {
    let mut cache = cache(SECOND, 3, 1 << 20);
    let clock = FakeClock::new();
    let key = key(&cache, 1);
    let ticket = cache
      .begin_capture(key, layout(10, 10), 100, &clock)
      .unwrap();
    cache.mark_acquired(&ticket).unwrap();
    cache.mark_copying(&ticket).unwrap();

    assert!(matches!(
      cache.finish_capture(&ticket, payload(100), &clock),
      CaptureOutcome::Inserted { .. }
    ));
    assert_eq!(
      cache.finish_capture(&ticket, payload(100), &clock),
      CaptureOutcome::DuplicateRelease { id: ticket.id() }
    );
    assert_eq!(
      cache.cancel_capture(&ticket),
      CaptureOutcome::DuplicateRelease { id: ticket.id() }
    );
    assert_eq!(cache.stats().duplicate_releases, 2);
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.retained_bytes(), 100);
  }

  #[test]
  fn cancellation_is_handled_at_every_phase() {
    let mut cache = cache(SECOND, 3, 1 << 20);
    let clock = FakeClock::new();

    // Pending.
    let pending = cache
      .begin_capture(key(&cache, 1), layout(1, 1), 10, &clock)
      .unwrap();
    assert_eq!(
      cache.cancel_capture(&pending),
      CaptureOutcome::Cancelled {
        id: pending.id(),
        phase: CapturePhase::Pending,
      }
    );
    assert!(matches!(
      cache.finish_capture(&pending, payload(10), &clock),
      CaptureOutcome::DuplicateRelease { .. }
    ));

    // Acquired.
    let acquired = cache
      .begin_capture(key(&cache, 2), layout(1, 1), 10, &clock)
      .unwrap();
    cache.mark_acquired(&acquired).unwrap();
    assert_eq!(
      cache.cancel_capture(&acquired),
      CaptureOutcome::Cancelled {
        id: acquired.id(),
        phase: CapturePhase::Acquired,
      }
    );

    // Copying: a late payload is a duplicate release.
    let copying = cache
      .begin_capture(key(&cache, 3), layout(1, 1), 10, &clock)
      .unwrap();
    cache.mark_acquired(&copying).unwrap();
    cache.mark_copying(&copying).unwrap();
    assert_eq!(
      cache.cancel_capture(&copying),
      CaptureOutcome::Cancelled {
        id: copying.id(),
        phase: CapturePhase::Copying,
      }
    );
    assert!(matches!(
      cache.finish_capture(&copying, payload(10), &clock),
      CaptureOutcome::DuplicateRelease { .. }
    ));

    // Inserted: there is nothing left to cancel.
    let inserted = cache
      .begin_capture(key(&cache, 4), layout(1, 1), 10, &clock)
      .unwrap();
    cache.mark_acquired(&inserted).unwrap();
    cache.mark_copying(&inserted).unwrap();
    assert!(matches!(
      cache.finish_capture(&inserted, payload(10), &clock),
      CaptureOutcome::Inserted { .. }
    ));
    assert!(matches!(
      cache.cancel_capture(&inserted),
      CaptureOutcome::DuplicateRelease { .. }
    ));

    let by_phase = &cache.stats().cancellations_by_phase;
    assert_eq!(by_phase.get(&CapturePhase::Pending), Some(&1));
    assert_eq!(by_phase.get(&CapturePhase::Acquired), Some(&1));
    assert_eq!(by_phase.get(&CapturePhase::Copying), Some(&1));
    assert_eq!(by_phase.get(&CapturePhase::Inserted), None);
  }

  #[test]
  fn finish_before_copying_is_a_wrong_phase() {
    let mut cache = cache(SECOND, 3, 1 << 20);
    let clock = FakeClock::new();
    let ticket = cache
      .begin_capture(key(&cache, 1), layout(1, 1), 10, &clock)
      .unwrap();

    assert_eq!(
      cache.finish_capture(&ticket, payload(10), &clock),
      CaptureOutcome::WrongPhase {
        actual: CapturePhase::Pending,
        expected: CapturePhase::Copying,
      }
    );
    assert_eq!(cache.stats().wrong_phase_rejections, 1);
    assert_eq!(cache.transient_bytes(), 0);
  }

  #[test]
  fn four_k_pair_is_an_expected_budget_fallback() {
    let four_k = SnapshotLayout::new(PixelSize::new(3840, 2160), 96);
    assert_eq!(four_k.bytes(), 33_177_600);
    assert!(four_k.bytes() < DEFAULT_MAX_BYTES);

    let mut cache = SnapshotCache::new(CacheConfig::default()).unwrap();
    let clock = FakeClock::new();
    let outgoing = key(&cache, 1);
    let incoming = key(&cache, 2);

    // One 4K image fits.
    assert!(matches!(
      insert(&mut cache, &clock, outgoing, four_k, four_k.bytes()),
      CaptureOutcome::Inserted { .. }
    ));
    assert_eq!(cache.retained_bytes(), four_k.bytes());

    // The second 4K image of the working pair does not, while the first is
    // pinned by the running switch.
    assert!(cache.pin(&outgoing));
    assert_eq!(
      cache.begin_capture(incoming, four_k, four_k.bytes(), &clock),
      Err(CacheError::BudgetExhausted {
        requested: four_k.bytes(),
        available: DEFAULT_MAX_BYTES - four_k.bytes(),
      })
    );
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.retained_bytes(), four_k.bytes());
  }

  #[test]
  fn revalidation_rejects_every_identity_field() {
    let base = layout(100, 100)
      .with_monitor_bounds(MonitorRect::new(-100, 0, 100, 100))
      .with_work_area(MonitorRect::new(-100, 0, 100, 80));

    let cases = [
      (
        base.with_size(PixelSize::new(101, 100)),
        LayoutMismatch::Dimensions {
          cached: base.size,
          current: PixelSize::new(101, 100),
        },
      ),
      (
        base.with_dpi(120),
        LayoutMismatch::Dpi {
          cached: 96,
          current: 120,
        },
      ),
      (
        base.with_rotation(Rotation::Rotate90),
        LayoutMismatch::Rotation {
          cached: Rotation::Identity,
          current: Rotation::Rotate90,
        },
      ),
      (
        base.with_monitor_bounds(MonitorRect::new(0, 0, 100, 100)),
        LayoutMismatch::MonitorBounds {
          cached: base.monitor_bounds,
          current: MonitorRect::new(0, 0, 100, 100),
        },
      ),
      (
        base.with_work_area(MonitorRect::new(-100, 0, 100, 60)),
        LayoutMismatch::WorkArea {
          cached: base.work_area,
          current: MonitorRect::new(-100, 0, 100, 60),
        },
      ),
    ];

    for (mutated, expected) in cases {
      let mut cache = cache(SECOND, 3, 1 << 20);
      let clock = FakeClock::new();
      let key = key(&cache, 1);
      insert(&mut cache, &clock, key, base, 100);

      match cache.lookup(&key, &mutated, &clock) {
        Lookup::Miss(miss) => {
          assert_eq!(miss.reason, MissReason::LayoutChanged);
          assert_eq!(miss.mismatch, Some(expected));
        }
        Lookup::Hit(hit) => panic!("expected mismatch, got hit {hit:?}"),
      }
      assert!(cache.is_empty());
    }
  }

  #[test]
  fn every_invalidation_event_drops_entries_and_cancels_captures() {
    let workspace = WorkspaceId::from_u128(1);
    let output = OutputId::new(1);
    let events = [
      InvalidationEvent::WindowAdded { workspace },
      InvalidationEvent::WindowRemoved { workspace },
      InvalidationEvent::WindowMoved { workspace },
      InvalidationEvent::WindowResized { workspace },
      InvalidationEvent::StackingChanged { workspace },
      InvalidationEvent::WorkspaceRecreated { workspace },
      InvalidationEvent::MonitorChanged { output },
      InvalidationEvent::BackgroundChanged,
      InvalidationEvent::Locked,
      InvalidationEvent::SessionSwitched {
        session: SessionId::new(2),
      },
      InvalidationEvent::Suspended,
      InvalidationEvent::DeviceLost,
      InvalidationEvent::Shutdown,
    ];

    for event in events {
      let mut cache = cache(SECOND, 3, 1 << 20);
      let clock = FakeClock::new();
      let cached_key = key(&cache, 1);
      insert(&mut cache, &clock, cached_key, layout(1, 1), 10);

      let capture_key = key(&cache, 2);
      let ticket = cache
        .begin_capture(capture_key, layout(1, 1), 10, &clock)
        .unwrap();

      let invalidation = cache.invalidate(event);
      assert_eq!(invalidation.dropped_entries, 1, "{event:?}");
      assert_eq!(invalidation.cancelled_captures, 1, "{event:?}");
      assert!(cache.is_empty());
      assert_eq!(cache.transient_bytes(), 0);

      // The late reply of the cancelled capture is still rejected.
      assert!(matches!(
        cache.finish_capture(&ticket, payload(10), &clock),
        CaptureOutcome::RejectedStale { .. }
      ));

      let fresh_key = key(&cache, 3);
      match event {
        InvalidationEvent::Locked
        | InvalidationEvent::Suspended
        | InvalidationEvent::DeviceLost => {
          assert!(cache.is_blocked());
          assert_eq!(
            cache.begin_capture(fresh_key, layout(1, 1), 10, &clock),
            Err(CacheError::Blocked)
          );
          cache.resume();
          assert!(cache
            .begin_capture(fresh_key, layout(1, 1), 10, &clock)
            .is_ok());
        }
        InvalidationEvent::Shutdown => {
          assert!(cache.is_closed());
          assert_eq!(
            cache.begin_capture(fresh_key, layout(1, 1), 10, &clock),
            Err(CacheError::Closed)
          );
          cache.resume();
          assert!(cache.is_blocked());
        }
        InvalidationEvent::SessionSwitched { .. } => {
          assert!(!cache.is_blocked());
          assert!(cache
            .begin_capture(fresh_key, layout(1, 1), 10, &clock)
            .is_ok());
        }
        _ => {
          assert!(!cache.is_blocked());
          assert!(cache
            .begin_capture(fresh_key, layout(1, 1), 10, &clock)
            .is_ok());
        }
      }
    }
  }

  #[test]
  fn shutdown_rejects_lookups_and_captures() {
    let mut cache = cache(SECOND, 3, 1 << 20);
    let clock = FakeClock::new();
    let cached_key = key(&cache, 1);
    insert(&mut cache, &clock, cached_key, layout(1, 1), 10);
    cache.invalidate(InvalidationEvent::Shutdown);

    assert_miss(
      cache.lookup(&cached_key, &layout(1, 1), &clock),
      MissReason::Closed,
    );
    let fresh = key(&cache, 2);
    assert_eq!(
      cache.begin_capture(fresh, layout(1, 1), 10, &clock),
      Err(CacheError::Closed)
    );
  }

  #[test]
  fn already_in_flight_capture_is_refused_for_the_same_key() {
    let mut cache = cache(SECOND, 3, 1 << 20);
    let clock = FakeClock::new();
    let key = key(&cache, 1);

    let _ticket =
      cache.begin_capture(key, layout(1, 1), 10, &clock).unwrap();
    assert_eq!(
      cache.begin_capture(key, layout(1, 1), 10, &clock),
      Err(CacheError::AlreadyInFlight(key))
    );
  }

  #[test]
  fn invalid_config_is_refused() {
    assert!(matches!(
      SnapshotCache::new(CacheConfig::new(SECOND, 0, 100)),
      Err(CacheError::InvalidConfig(_))
    ));
    assert!(matches!(
      SnapshotCache::new(CacheConfig::new(SECOND, 3, 0)),
      Err(CacheError::InvalidConfig(_))
    ));
  }

  #[test]
  fn transient_and_retained_bytes_are_reported_separately() {
    let mut cache = cache(SECOND, 3, 1 << 20);
    let clock = FakeClock::new();
    let retained = key(&cache, 1);
    let ticket = cache
      .begin_capture(retained, layout(1, 1), 0, &clock)
      .unwrap();
    cache.mark_acquired(&ticket).unwrap();
    cache.mark_copying(&ticket).unwrap();
    assert!(matches!(
      cache.finish_capture(&ticket, payload(100), &clock),
      CaptureOutcome::Inserted { .. }
    ));

    let transient = key(&cache, 2);
    let ticket = cache
      .begin_capture(transient, layout(1, 1), 40, &clock)
      .unwrap();

    assert_eq!(cache.retained_bytes(), 100);
    assert_eq!(cache.transient_bytes(), 40);
    assert_eq!(cache.total_bytes(), 140);
    assert_eq!(cache.stats().peak_retained_bytes, 100);
    assert_eq!(cache.stats().peak_transient_bytes, 40);

    cache.cancel_capture(&ticket);
    assert_eq!(cache.transient_bytes(), 0);
    assert_eq!(cache.retained_bytes(), 100);
  }
}
