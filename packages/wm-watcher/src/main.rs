// The `windows` or `console` subsystem (default is `console`) determines
// whether a console window is spawned on launch, if not already ran
// through a console. The following prevents this additional console window
// in release mode.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Context;

/// Waits independently of the WM's IPC server, including during pause.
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
