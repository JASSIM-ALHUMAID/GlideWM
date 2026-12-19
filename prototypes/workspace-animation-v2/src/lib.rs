//! Shared building blocks of the V2 workspace-animation probe.
//!
//! The library is shared by the `wa2-probe` and `wa2-helper` binaries and
//! by the scenario modules that later agents fill in. It intentionally
//! mirrors the structure of GlideWM's animation code where the probe needs
//! the same math (geometry, curve sampling), and keeps all Win32 interop
//! in dedicated modules (`compose`, `fixtures`, `report`).
//!
//! The probe is a standalone workspace: nothing in here is compiled into
//! the WM itself.

pub mod cache;
pub mod capture_duplication;
pub mod compose;
pub mod curve;
pub mod fixtures;
pub mod geometry;
pub mod hosts;
pub mod metrics;
pub mod report;
pub mod scenario;
