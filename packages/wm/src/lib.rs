//! Core of the `GlideWM` window manager.
//!
//! The binary in `main.rs` is a thin entry point: it wires the platform
//! event loop to the [`wm::WindowManager`], which owns all state and
//! decision making. Keeping the core in a library target also lets
//! integration tests and benchmarks (see `benches/`) drive the layouts and
//! container tree directly.

#![feature(iterator_try_collect)]
// The library target is an implementation detail of the application (used
// by its tests and benchmarks), not a public API. `must_use` suggestions
// on every getter would be noise, and marking the `&mut self` builder
// methods would warn at their own call sites.
#![allow(clippy::must_use_candidate)]

pub mod animation;
pub mod commands;
mod events;
pub mod ipc_server;
pub mod layouts;
pub mod models;
pub mod pending_sync;
pub mod sys_tray;
pub mod traits;
pub mod user_config;
pub mod wm;
pub mod wm_state;

#[cfg(test)]
mod test_utils;
