//! Probe-side management of the source-helper process.
//!
//! The helper owns every foreign source window, so the probe never has to
//! create a window on another process's behalf. Windows are located by
//! process ID and class name, and controlled with window messages.

use std::{
  path::PathBuf,
  process::{Child, Command},
  thread,
  time::{Duration, Instant},
};

use windows::{
  Win32::{
    Foundation::{BOOL, HWND, LPARAM, TRUE},
    System::Threading::GetCurrentProcessId,
    UI::WindowsAndMessaging::{
      EnumWindows, GetClassNameW, GetWindowThreadProcessId, PostMessageW,
    },
  },
};

use dcomp_probe::{SOURCE_CLASS, WM_PROBE_QUIT};

/// Kind of source fixture owned by the helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperKind {
  /// Layered top-level window with a uniform 70% alpha.
  Layered70,
  /// Layered top-level window with per-pixel alpha.
  PerPixel,
  /// Ordinary top-level window.
  Plain,
}

impl HelperKind {
  /// Command-line value understood by the helper.
  const fn as_arg(self) -> &'static str {
    match self {
      Self::Layered70 => "layered70",
      Self::PerPixel => "per-pixel",
      Self::Plain => "plain",
    }
  }
}

/// Geometry and kind of the source windows to spawn.
#[derive(Clone, Copy, Debug)]
pub struct SourceSpec {
  pub kind: HelperKind,
  pub count: u32,
  pub x: i32,
  pub y: i32,
  pub width: i32,
  pub height: i32,
}

/// A running helper process and the windows it owns.
pub struct Helper {
  child: Child,
  windows: Vec<HWND>,
}

impl Helper {
  /// Spawns a helper and waits for its windows to appear.
  pub fn spawn(spec: SourceSpec) -> Result<Self, String> {
    let executable = helper_path()?;
    let probe_pid = current_process_id();

    let child = Command::new(&executable)
      .arg("--kind")
      .arg(spec.kind.as_arg())
      .arg("--x")
      .arg(spec.x.to_string())
      .arg("--y")
      .arg(spec.y.to_string())
      .arg("--w")
      .arg(spec.width.to_string())
      .arg("--h")
      .arg(spec.height.to_string())
      .arg("--count")
      .arg(spec.count.to_string())
      .arg("--probe-pid")
      .arg(probe_pid.to_string())
      .spawn()
      .map_err(|err| format!("spawn {executable:?}: {err}"))?;

    let pid = child.id();
    let mut helper = Self {
      child,
      windows: Vec::new(),
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
      helper.windows = windows_of_process(pid);
      if helper.windows.len() >= spec.count as usize {
        return Ok(helper);
      }
      thread::sleep(Duration::from_millis(25));
    }

    Err(format!(
      "helper {pid} only created {}/{} windows",
      helper.windows.len(),
      spec.count
    ))
  }

  /// First source window of the helper.
  pub fn first_window(&self) -> Result<HWND, String> {
    self
      .windows
      .first()
      .copied()
      .ok_or_else(|| "helper has no source window".to_string())
  }

  /// Posts a control message to every source window.
  pub fn send(&self, message: u32) {
    for window in &self.windows {
      // SAFETY: The handles belong to the helper process; a closed window
      // makes the call fail without memory effects.
      unsafe {
        let _ = PostMessageW(*window, message, windows::Win32::Foundation::WPARAM(0), LPARAM(0));
      }
    }
  }
}

impl Drop for Helper {
  fn drop(&mut self) {
    self.send(WM_PROBE_QUIT);

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
      match self.child.try_wait() {
        Ok(Some(_)) => return,
        Ok(None) => thread::sleep(Duration::from_millis(20)),
        Err(_) => break,
      }
    }

    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

/// Absolute path of the helper executable next to the probe.
fn helper_path() -> Result<PathBuf, String> {
  let probe = std::env::current_exe()
    .map_err(|err| format!("current_exe: {err}"))?;
  let helper = probe.with_file_name("source-helper.exe");
  if helper.exists() {
    Ok(helper)
  } else {
    Err(format!("helper executable not found: {helper:?}"))
  }
}

/// Process ID of the probe.
fn current_process_id() -> u32 {
  // SAFETY: `GetCurrentProcessId` has no preconditions.
  unsafe { GetCurrentProcessId() }
}

/// Finds the top-level windows of `pid` that use the source class.
fn windows_of_process(pid: u32) -> Vec<HWND> {
  let mut context = FindContext {
    pid,
    windows: Vec::new(),
  };

  // SAFETY: The context lives for the duration of the call; the callback
  // only writes into it.
  unsafe {
    let _ = EnumWindows(
      Some(find_source_windows),
      LPARAM((&raw mut context).cast::<core::ffi::c_void>() as isize),
    );
  }

  context.windows
}

/// Enumeration state of [`windows_of_process`].
struct FindContext {
  pid: u32,
  windows: Vec<HWND>,
}

/// Callback collecting source windows of the helper process.
unsafe extern "system" fn find_source_windows(
  window: HWND,
  lparam: LPARAM,
) -> BOOL {
  // SAFETY: `lparam` points to the `FindContext` of the ongoing call.
  let context = &mut *(lparam.0 as *mut FindContext);

  let mut pid = 0_u32;
  GetWindowThreadProcessId(window, Some(&raw mut pid));

  if pid == context.pid && has_class(window, SOURCE_CLASS) {
    context.windows.push(window);
  }

  TRUE
}

/// Whether a window uses the given class name.
fn has_class(window: HWND, expected: windows::core::PCWSTR) -> bool {
  let mut buffer = [0_u16; 128];

  // SAFETY: The buffer is valid for its whole length.
  let length = unsafe { GetClassNameW(window, &mut buffer) };
  if length <= 0 {
    return false;
  }

  let expected = unsafe { expected.as_wide() };
  buffer.get(..expected.len()) == Some(expected)
}
