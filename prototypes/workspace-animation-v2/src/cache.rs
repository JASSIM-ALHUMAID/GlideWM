//! Snapshot cache for scenario C2.
//!
//! FILL by the C2 agent. The planned shape (V2 plan §C2):
//!
//! - Keys by session, monitor/output identity, workspace UUID and layout
//!   generation; every use revalidates dimensions, DPI, rotation, format,
//!   monitor bounds and work area.
//! - Stores the capture timestamp and generation for freshness (initial
//!   age limit: 2 s, tested at 0.5 / 2 / 10 s).
//! - Invalidates on window add/remove/move/resize, stacking changes,
//!   workspace recreation, monitor changes, background changes, lock,
//!   session switch, suspend, device loss and shutdown; late captures
//!   after invalidation are rejected.
//! - Caps the payload at three entries and 32 MiB total, evicting least
//!   recently used unpinned entries.
//! - Keeps snapshots in volatile GPU resources only.

/// Placeholder for the snapshot cache types.
///
/// FILL by the C2 agent.
#[derive(Debug)]
pub struct SnapshotCache {
  _private: (),
}

impl SnapshotCache {
  /// Creates an empty cache.
  ///
  /// FILL by the C2 agent.
  ///
  /// # Errors
  ///
  /// The stub always fails.
  pub fn new() -> anyhow::Result<Self> {
    anyhow::bail!(
      "cache::SnapshotCache::new is not implemented yet (FILL by C2 agent)"
    )
  }
}
