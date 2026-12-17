// The `windows` or `console` subsystem (default is `console`) determines
// whether a console window is spawned on launch, if not already ran
// through a console. The following prevents this additional console window
// in release mode.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Context;

/// Waits for the WM process to exit and restores any windows it left
/// hidden.
///
/// Recovery is property-based (see `wm_platform::recovery`), so it
/// doesn't rely on IPC events: a window that was managed before the
/// watcher started is still found through the markers on its handle. On a
/// clean WM exit the WM has already restored its windows and cleared the
/// markers, which leaves the watcher nothing to do.
fn main() -> anyhow::Result<()> {
  tracing_subscriber::fmt().init();

  let pid = std::env::args()
    .nth(1)
    .context("Expected the GlideWM process ID.")?
    .parse::<u32>()
    .context("Invalid GlideWM process ID.")?;
  wm_platform::recovery::watch_process(pid)?;
  Ok(())
}
