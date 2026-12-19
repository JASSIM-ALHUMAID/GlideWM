//! Foreign fixture window owner of the V2 probe.
//!
//! The helper creates `--count` fixture windows inside the given area,
//! paints the shared fixture scene and advances its phase counter every
//! 120 ms. One window (the first) applies move requests with a `--slow-ms`
//! delay while its message loop stays responsive.
//!
//! The helper watches the probe process on a dedicated thread
//! (`OpenProcess(SYNCHRONIZE)` + `WaitForSingleObject`) and exits when the
//! probe dies, so a crashed probe never leaves fixture windows behind.

use std::{env, process, thread, time::Duration};

use anyhow::{bail, Context, Result};
use windows::Win32::{
  Foundation::{CloseHandle, BOOL, LPARAM, RECT, WPARAM},
  System::Threading::{
    GetCurrentThreadId, OpenProcess, WaitForSingleObject, INFINITE,
    PROCESS_SYNCHRONIZE,
  },
  UI::WindowsAndMessaging::{
    DestroyWindow, DispatchMessageW, GetMessageW, PostThreadMessageW,
    TranslateMessage, MSG, WM_QUIT,
  },
};
use workspace_animation_v2::fixtures::{self, FixtureConfig};

/// Time the helper waits for its message loop to react to a quit request
/// before terminating the process.
const GRACE_AFTER_QUIT: Duration = Duration::from_secs(2);

/// Maximum number of fixture columns in the test area.
const MAX_COLUMNS: u32 = 4;

/// Gap between a fixture and its grid cell, in pixels.
const CELL_INSET: i32 = 6;

fn main() {
  if let Err(err) = run() {
    eprintln!("wa2-helper: {err:#}");
    process::exit(1);
  }
}

fn run() -> Result<()> {
  let args = Args::parse(env::args().skip(1))?;

  // SAFETY: `GetCurrentThreadId` has no preconditions.
  let thread_id = unsafe { GetCurrentThreadId() };

  if let Some(probe_pid) = args.probe_pid {
    if !watch_probe(probe_pid, thread_id)? {
      return Ok(());
    }
  }

  let area = args.area();
  let count = args.count.max(1);
  let per_workspace = count.div_ceil(2);
  let mut windows = Vec::new();

  for index in 0..count {
    let config = FixtureConfig {
      rect: layout(index, count, area),
      workspace: 1 + index / per_workspace,
      index: index % per_workspace,
      slow_ms: if index == 0 { args.slow_ms } else { 0 },
    };

    let window = fixtures::create_fixture_window(config)
      .with_context(|| format!("create fixture window {index}"))?;
    windows.push(window);
  }

  let mut message = MSG::default();
  loop {
    // SAFETY: `message` is a valid writable `MSG`.
    let result = unsafe { GetMessageW(&raw mut message, None, 0, 0) };

    if result.0 == -1 {
      bail!("GetMessageW failed: {}", windows::core::Error::from_win32());
    }

    if !result.as_bool() {
      break;
    }

    // SAFETY: The message was filled in by `GetMessageW`.
    unsafe {
      let _ = TranslateMessage(&raw const message);
      DispatchMessageW(&raw const message);
    }
  }

  // Destroy the fixtures on their owner thread.
  for window in windows {
    // SAFETY: The windows were created on this thread and are destroyed
    // once.
    let _ = unsafe { DestroyWindow(window) };
  }

  Ok(())
}

/// Waits for the probe process and quits the helper when it exits.
///
/// Returns `false` when the probe is already gone, so no fixture is
/// created.
fn watch_probe(probe_pid: u32, thread_id: u32) -> Result<bool> {
  // SAFETY: `OpenProcess` validates the pid and returns an owned handle.
  let process = unsafe {
    OpenProcess(PROCESS_SYNCHRONIZE, BOOL::from(false), probe_pid)
  };

  let process = match process {
    Ok(handle) => handle,
    Err(_) => return Ok(false),
  };

  thread::spawn(move || {
    // SAFETY: The handle is valid and owned by this closure.
    unsafe {
      let _ = WaitForSingleObject(process, INFINITE);
    }
    // SAFETY: Closing the handle exactly once.
    unsafe {
      let _ = CloseHandle(process);
    }

    // Ask the owner thread to destroy the fixtures and leave its loop.
    // SAFETY: `thread_id` identifies the helper's UI thread.
    unsafe {
      let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
    }

    // If the UI thread is stuck, the process still has to go.
    thread::sleep(GRACE_AFTER_QUIT);
    process::exit(0);
  });

  Ok(true)
}

/// Rectangle of one fixture in the test area.
fn layout(index: u32, count: u32, area: RECT) -> RECT {
  let columns = count.clamp(1, MAX_COLUMNS);
  let rows = count.div_ceil(columns);

  let columns_i32 = i32::try_from(columns).unwrap_or(i32::MAX);
  let rows_i32 = i32::try_from(rows).unwrap_or(i32::MAX);
  let index_i32 = i32::try_from(index).unwrap_or(0);

  let cell_width = (area.right - area.left) / columns_i32;
  let cell_height = (area.bottom - area.top) / rows_i32;

  let column = index_i32 % columns_i32;
  let row = index_i32 / columns_i32;

  let left = area.left + column * cell_width;
  let top = area.top + row * cell_height;

  RECT {
    left: left + CELL_INSET,
    top: top + CELL_INSET,
    right: (left + cell_width - CELL_INSET).max(left + CELL_INSET + 1),
    bottom: (top + cell_height - CELL_INSET).max(top + CELL_INSET + 1),
  }
}

/// Parsed command line of the helper.
struct Args {
  /// Probe process to watch, if any.
  probe_pid: Option<u32>,
  /// Number of fixture windows.
  count: u32,
  /// Slow-move delay of the first fixture, in milliseconds.
  slow_ms: u32,
  /// Test area origin.
  x: i32,
  y: i32,
  /// Test area size.
  width: i32,
  height: i32,
}

impl Args {
  /// Parses the command line.
  ///
  /// # Errors
  ///
  /// Returns an error for unknown flags, missing values and invalid
  /// numbers.
  fn parse(args: impl Iterator<Item = String>) -> Result<Self> {
    let mut parsed = Self {
      probe_pid: None,
      count: 1,
      slow_ms: 0,
      x: 160,
      y: 160,
      width: 1280,
      height: 720,
    };

    let mut args = args;
    while let Some(flag) = args.next() {
      match flag.as_str() {
        "--probe-pid" => {
          parsed.probe_pid = Some(next_number(&mut args, &flag)?)
        }
        "--count" => parsed.count = next_number(&mut args, &flag)?,
        "--slow-ms" => parsed.slow_ms = next_number(&mut args, &flag)?,
        "--x" => parsed.x = next_number(&mut args, &flag)?,
        "--y" => parsed.y = next_number(&mut args, &flag)?,
        "--w" => parsed.width = next_number(&mut args, &flag)?,
        "--h" => parsed.height = next_number(&mut args, &flag)?,
        other => bail!("unknown argument: {other}"),
      }
    }

    Ok(parsed)
  }

  /// The test area rectangle.
  fn area(&self) -> RECT {
    RECT {
      left: self.x,
      top: self.y,
      right: self.x.saturating_add(self.width.max(1)),
      bottom: self.y.saturating_add(self.height.max(1)),
    }
  }
}

/// Reads and parses the value following a flag.
fn next_number<T>(
  args: &mut impl Iterator<Item = String>,
  flag: &str,
) -> Result<T>
where
  T: std::str::FromStr,
  T::Err: std::fmt::Display,
{
  let value = args
    .next()
    .ok_or_else(|| anyhow::anyhow!("{flag} requires a value"))?;
  value
    .parse::<T>()
    .map_err(|err| anyhow::anyhow!("parse {flag} value {value:?}: {err}"))
}
